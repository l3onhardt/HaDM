//! HTTP resource probing, strong validator extraction (`ETag`, `Last-Modified`, expected SHA-256),
//! `Content-Range` / `Retry-After` parsing, and safe `206` verification before segmented fan-out.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, DATE, ETAG,
    HeaderValue, IF_RANGE, LAST_MODIFIED, RANGE, RETRY_AFTER,
};
use http::{HeaderMap, Method, StatusCode};
use pdm_core::{Fault, Op, TaskId};
use url::Url;

use crate::security::{resolve_filename, sanitize_client_headers};
use crate::transport::{HttpRequest, HttpResponse, HttpTransport, protocol_label};

/// Per-task HTTP request metadata (method, allowlisted headers, optional POST body, expected digest).
#[derive(Clone, Debug)]
pub struct HttpRequestMeta {
    pub method: Method,
    pub headers: HeaderMap,
    pub body: Option<Bytes>,
    pub expected_sha256: Option<[u8; 32]>,
    pub explicit_filename: Option<String>,
    pub credential_partition: u64,
}

impl Default for HttpRequestMeta {
    fn default() -> Self {
        Self {
            method: Method::GET,
            headers: HeaderMap::new(),
            body: None,
            expected_sha256: None,
            explicit_filename: None,
            credential_partition: 0,
        }
    }
}

/// Optional provider resolving decrypted headers, HTTP method, and POST body for a task & `source_rev`.
pub trait RequestContextProvider: Send + Sync {
    fn resolve(
        &self,
        task_id: TaskId,
        source_rev: u64,
        credential_ref: Option<TaskId>,
    ) -> Op<'_, HttpRequestMeta>;
}

/// Strong validator used for `If-Range` and cross-session / `refresh-source` identity guarantees.
///
/// Weak ETags (`W/"..."`) are strictly rejected per RFC 9110 §8.8.3 and `docs/architecture.md` §5.2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StrongValidator {
    ETag(String),
    LastModified(String),
    ExpectedSha256([u8; 32]),
}

impl StrongValidator {
    /// Returns the value suitable for an `If-Range` HTTP request header, if applicable.
    pub fn as_if_range_value(&self) -> Option<&str> {
        match self {
            Self::ETag(tag) | Self::LastModified(tag) => Some(tag.as_str()),
            Self::ExpectedSha256(_) => None,
        }
    }

    /// Stable identity component for `.pdm.meta` / `Store::open` / `refresh-source` comparison.
    pub fn identity_tag(&self) -> String {
        match self {
            Self::ETag(tag) => format!("etag:{tag}"),
            Self::LastModified(lm) => format!("lm:{lm}"),
            Self::ExpectedSha256(digest) => {
                let mut hex = String::with_capacity(64);
                for b in digest {
                    use std::fmt::Write as _;
                    let _ = write!(&mut hex, "{b:02x}");
                }
                format!("sha256:{hex}")
            }
        }
    }
}

/// Parsed `Content-Range` response header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentRange {
    /// `bytes <start>-<end_incl>/<total_or_star>`
    Range {
        start: u64,
        end_incl: u64,
        total: Option<u64>,
    },
    /// `bytes */<complete_length>` (used with `416 Range Not Satisfiable`)
    Unsatisfied { total: u64 },
}

/// Metadata discovered during HTTP probing.
#[derive(Clone, Debug)]
pub struct ProbeMetadata {
    pub final_url: Url,
    pub filename: String,
    pub mime: Option<String>,
    pub protocol: String,
    pub total_bytes: Option<u64>,
    pub validator: Option<StrongValidator>,
    pub supports_range_206: bool,
    pub resumable: bool,
    pub can_segment: bool,
    pub identity: Vec<u8>,
}

/// Output of `probe_http_resource`: metadata plus an optional already-open `200 OK` streaming response
/// to reuse directly as a single-stream transfer (avoiding duplicate `POST` or single-use signed URL fetches).
pub struct HttpProbeOutcome {
    pub meta: ProbeMetadata,
    pub prefetched_response: Option<HttpResponse>,
}

/// Options governing HTTP probing behavior.
#[derive(Clone, Debug)]
pub struct ProbeOptions {
    pub skip_head: bool,
    pub min_segmented_bytes: u64,
    pub require_strong_validator: bool,
    pub probe_timeout: Duration,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            skip_head: false,
            min_segmented_bytes: 8 * 1024 * 1024,
            require_strong_validator: true,
            probe_timeout: Duration::from_secs(10),
        }
    }
}

/// Parses an HTTP `Content-Range` header strictly per RFC 9110 §14.4.
pub fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("bytes ")
        .or_else(|| trimmed.strip_prefix("BYTES "))?
        .trim();

    if let Some(total_str) = rest.strip_prefix("*/") {
        let total = total_str.trim().parse::<u64>().ok()?;
        return Some(ContentRange::Unsatisfied { total });
    }

    let (range_part, total_part) = rest.split_once('/')?;
    let (start_str, end_str) = range_part.split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end_incl = end_str.trim().parse::<u64>().ok()?;
    if end_incl < start {
        return None;
    }

    let total = if total_part.trim() == "*" {
        None
    } else {
        let t = total_part.trim().parse::<u64>().ok()?;
        if end_incl >= t {
            return None;
        }
        Some(t)
    };

    Some(ContentRange::Range {
        start,
        end_incl,
        total,
    })
}

/// Parses an HTTP `Retry-After` header (delta-seconds or IMF-fixdate/HTTP-date).
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let val = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = val.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let target_time = httpdate::parse_http_date(val).ok()?;
    let now = SystemTime::now();
    Some(
        target_time
            .duration_since(now)
            .unwrap_or(Duration::ZERO),
    )
}

/// Extracts a strong validator from HTTP response headers (and optional expected SHA-256).
///
/// Priority:
/// 1. Expected trusted SHA-256 (if supplied by caller)
/// 2. Strong `ETag` (strictly rejecting weak `W/"..."` / `w/"..."`)
/// 3. RFC 9110 §8.8.2.2 strong `Last-Modified` (at least 1s older than `Date` or current wall clock)
pub fn extract_strong_validator(
    headers: &HeaderMap,
    expected_sha256: Option<[u8; 32]>,
) -> Option<StrongValidator> {
    if let Some(digest) = expected_sha256 {
        return Some(StrongValidator::ExpectedSha256(digest));
    }

    if let Some(etag_val) = headers.get(ETAG)
        && let Ok(etag_str) = etag_val.to_str()
    {
        let trimmed = etag_str.trim();
        // Reject weak ETags (W/"..." or w/"...") per RFC 9110 §8.8.3.
        if !trimmed.starts_with("W/")
            && !trimmed.starts_with("w/")
            && trimmed.len() >= 2
            && trimmed.starts_with('"')
            && trimmed.ends_with('"')
        {
            return Some(StrongValidator::ETag(trimmed.to_string()));
        }
        // If server explicitly returned a weak ETag, do NOT silently downgrade to Last-Modified
        // for ranged resume unless Last-Modified itself is strictly strong.
    }

    if let Some(lm_val) = headers.get(LAST_MODIFIED)
        && let Ok(lm_str) = lm_val.to_str()
    {
        let trimmed = lm_str.trim();
        if let Ok(lm_time) = httpdate::parse_http_date(trimmed) {
            let reference = headers
                .get(DATE)
                .and_then(|d| d.to_str().ok())
                .and_then(|s| httpdate::parse_http_date(s.trim()).ok())
                .unwrap_or_else(SystemTime::now);

            // RFC 9110 §8.8.2.2: Last-Modified is strong if origin Date is >= 1s after Last-Modified.
            if let Ok(age) = reference.duration_since(lm_time)
                && age >= Duration::from_secs(1)
            {
                return Some(StrongValidator::LastModified(trimmed.to_string()));
            }
        }
    }

    None
}

fn parse_content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn parse_mime(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let essence = raw.split(';').next()?.trim().to_ascii_lowercase();
    (!essence.is_empty()).then_some(essence)
}

/// Builds a deterministic resource identity binding `(origin, validator, total_bytes)`.
pub fn build_resource_identity(
    final_url: &Url,
    validator: Option<&StrongValidator>,
    total_bytes: Option<u64>,
) -> Vec<u8> {
    let scheme = final_url.scheme().to_ascii_lowercase();
    let host = final_url.host_str().unwrap_or("").to_ascii_lowercase();
    let port = final_url.port_or_known_default().unwrap_or(0);
    let val_tag = validator
        .map(StrongValidator::identity_tag)
        .unwrap_or_else(|| format!("unverified:{}", final_url.path()));
    let size_tag = total_bytes
        .map(|s| s.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    format!("http:v1|{scheme}://{host}:{port}|{val_tag}|{size_tag}").into_bytes()
}

/// Probes an HTTP(S) resource:
/// - For `POST`: executes once and retains the live response body for single-stream consumption.
/// - For `GET`: tries `HEAD` first (falling back to `GET Range: bytes=0-0` on 403/405/501 or missing length),
///   verifies real `206 Partial Content` + `Content-Range` + strong validator before enabling segmentation,
///   and gracefully falls back to single-stream download (reusing the `200 OK` body) if ranges are unsupported.
pub async fn probe_http_resource(
    transport: &Arc<dyn HttpTransport>,
    url: Url,
    meta: &HttpRequestMeta,
    options: &ProbeOptions,
) -> Result<HttpProbeOutcome, Fault> {
    let base_headers = sanitize_client_headers(&meta.headers);

    // Non-GET requests (e.g., POST form/API downloads with Content-Type + body) execute once
    // and stream directly without HEAD or Range fan-out.
    if meta.method != Method::GET {
        let req = HttpRequest {
            method: meta.method.clone(),
            url,
            headers: base_headers,
            body: meta.body.clone(),
            credential_partition: meta.credential_partition,
            request_id: 1,
        };
        let resp = execute_with_timeout(transport, req, options.probe_timeout).await?;
        check_probe_status(&resp)?;

        let total_bytes = parse_content_length(&resp.headers);
        let validator = extract_strong_validator(&resp.headers, meta.expected_sha256);
        let filename = resolve_filename(
            meta.explicit_filename.as_deref(),
            resp.headers.get(CONTENT_DISPOSITION),
            &resp.final_url,
        );
        let mime = parse_mime(&resp.headers);
        let protocol = protocol_label(resp.version).to_string();
        let identity = build_resource_identity(&resp.final_url, validator.as_ref(), total_bytes);

        return Ok(HttpProbeOutcome {
            meta: ProbeMetadata {
                final_url: resp.final_url.clone(),
                filename,
                mime,
                protocol,
                total_bytes,
                validator,
                supports_range_206: false,
                resumable: false,
                can_segment: false,
                identity,
            },
            prefetched_response: Some(resp),
        });
    }

    struct HeadProbeInfo {
        headers: HeaderMap,
        total_bytes: Option<u64>,
        validator: Option<StrongValidator>,
    }

    // Step 1: Attempt HEAD unless skipped.
    let mut head_info: Option<HeadProbeInfo> = None;
    let mut probe_url = url.clone();

    if !options.skip_head {
        let head_req = HttpRequest {
            method: Method::HEAD,
            url: url.clone(),
            headers: base_headers.clone(),
            body: None,
            credential_partition: meta.credential_partition,
            request_id: 1,
        };
        if let Ok(head_resp) = execute_with_timeout(transport, head_req, options.probe_timeout).await
        {
            match head_resp.status {
                StatusCode::OK => {
                    let total = parse_content_length(&head_resp.headers);
                    let validator =
                        extract_strong_validator(&head_resp.headers, meta.expected_sha256);
                    let protocol = protocol_label(head_resp.version).to_string();
                    probe_url = head_resp.final_url.clone();

                    // Empty 0-byte resource needs no range probe.
                    if total == Some(0) {
                        let filename = resolve_filename(
                            meta.explicit_filename.as_deref(),
                            head_resp.headers.get(CONTENT_DISPOSITION),
                            &head_resp.final_url,
                        );
                        let mime = parse_mime(&head_resp.headers);
                        let identity = build_resource_identity(
                            &head_resp.final_url,
                            validator.as_ref(),
                            Some(0),
                        );
                        return Ok(HttpProbeOutcome {
                            meta: ProbeMetadata {
                                final_url: head_resp.final_url,
                                filename,
                                mime,
                                protocol,
                                total_bytes: Some(0),
                                validator,
                                supports_range_206: false,
                                resumable: false,
                                can_segment: false,
                                identity,
                            },
                            prefetched_response: None,
                        });
                    }

                    // If server explicitly advertises `Accept-Ranges: none`, skip range probe.
                    let explicit_no_ranges = head_resp
                        .headers
                        .get(ACCEPT_RANGES)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|s| s.trim().eq_ignore_ascii_case("none"));

                    if let Some(len) = total
                        && (explicit_no_ranges
                            || (options.require_strong_validator && validator.is_none()))
                    {
                        let filename = resolve_filename(
                            meta.explicit_filename.as_deref(),
                            head_resp.headers.get(CONTENT_DISPOSITION),
                            &head_resp.final_url,
                        );
                        let mime = parse_mime(&head_resp.headers);
                        let identity = build_resource_identity(
                            &head_resp.final_url,
                            validator.as_ref(),
                            Some(len),
                        );
                        return Ok(HttpProbeOutcome {
                            meta: ProbeMetadata {
                                final_url: head_resp.final_url,
                                filename,
                                mime,
                                protocol,
                                total_bytes: Some(len),
                                validator,
                                supports_range_206: false,
                                resumable: false,
                                can_segment: false,
                                identity,
                            },
                            prefetched_response: None,
                        });
                    }

                    head_info = Some(HeadProbeInfo {
                        headers: head_resp.headers,
                        total_bytes: total,
                        validator,
                    });
                }
                StatusCode::GONE => {
                    return Err(map_http_status_fault(&head_resp));
                }
                StatusCode::TOO_MANY_REQUESTS => {
                    return Err(map_http_status_fault(&head_resp));
                }
                // 401 / 403 / 405 / 501 / 503 or other HEAD rejections fall through to Range GET.
                _ => {}
            }
        }
    }

    // Step 2: Verify true `206 Partial Content` via `GET Range: bytes=0-0`.
    let mut range_headers = base_headers.clone();
    range_headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));
    if let Some(HeadProbeInfo {
        validator: Some(val),
        ..
    }) = &head_info
        && let Some(if_range) = val.as_if_range_value()
        && let Ok(hv) = HeaderValue::from_str(if_range)
    {
        range_headers.insert(IF_RANGE, hv);
    }

    let range_req = HttpRequest {
        method: Method::GET,
        url: probe_url.clone(),
        headers: range_headers,
        body: None,
        credential_partition: meta.credential_partition,
        request_id: 2,
    };

    let mut resp = execute_with_timeout(transport, range_req, options.probe_timeout).await?;

    match resp.status {
        StatusCode::PARTIAL_CONTENT => {
            let parsed_range = resp
                .headers
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range);

            let total_from_range = match parsed_range {
                Some(ContentRange::Range {
                    start: 0,
                    end_incl: 0,
                    total: Some(total),
                }) => Some(total),
                Some(ContentRange::Range {
                    start: 0,
                    total: Some(total),
                    ..
                }) => Some(total),
                _ => None,
            };

            // Drain only the 1-byte probe body (bounded to 16 KiB) so misbehaving servers
            // returning a large 206 body never stall probing.
            if matches!(
                parsed_range,
                Some(ContentRange::Range {
                    start: 0,
                    end_incl: 0,
                    ..
                })
            ) {
                let mut drained = 0usize;
                while drained < 16 * 1024 {
                    match resp.body.next_chunk().await {
                        Ok(Some(chunk)) => drained = drained.saturating_add(chunk.len()),
                        _ => break,
                    }
                }
            }

            let head_headers = head_info.as_ref().map(|h| &h.headers);
            let total_bytes = total_from_range
                .or_else(|| head_info.as_ref().and_then(|h| h.total_bytes));
            let validator = extract_strong_validator(&resp.headers, meta.expected_sha256)
                .or_else(|| head_info.as_ref().and_then(|h| h.validator.clone()));
            let cd = resp
                .headers
                .get(CONTENT_DISPOSITION)
                .or_else(|| head_headers.and_then(|h| h.get(CONTENT_DISPOSITION)));
            let filename =
                resolve_filename(meta.explicit_filename.as_deref(), cd, &resp.final_url);
            let mime = parse_mime(&resp.headers)
                .or_else(|| head_headers.and_then(parse_mime));
            let protocol = protocol_label(resp.version).to_string();

            let verified_206 = total_from_range.is_some();
            let has_valid_validator =
                validator.is_some() || !options.require_strong_validator;
            let resumable = verified_206 && has_valid_validator;
            let can_segment = resumable
                && total_bytes.is_some_and(|len| len >= options.min_segmented_bytes);
            let identity =
                build_resource_identity(&resp.final_url, validator.as_ref(), total_bytes);

            Ok(HttpProbeOutcome {
                meta: ProbeMetadata {
                    final_url: resp.final_url,
                    filename,
                    mime,
                    protocol,
                    total_bytes,
                    validator,
                    supports_range_206: verified_206,
                    resumable,
                    can_segment,
                    identity,
                },
                prefetched_response: None,
            })
        }
        StatusCode::OK => {
            // Server ignored Range and returned full 200 OK stream — reuse this response directly!
            let total_bytes = parse_content_length(&resp.headers)
                .or_else(|| head_info.as_ref().and_then(|h| h.total_bytes));
            let validator = extract_strong_validator(&resp.headers, meta.expected_sha256)
                .or_else(|| head_info.as_ref().and_then(|h| h.validator.clone()));
            let filename = resolve_filename(
                meta.explicit_filename.as_deref(),
                resp.headers.get(CONTENT_DISPOSITION),
                &resp.final_url,
            );
            let mime = parse_mime(&resp.headers);
            let protocol = protocol_label(resp.version).to_string();
            let identity =
                build_resource_identity(&resp.final_url, validator.as_ref(), total_bytes);

            Ok(HttpProbeOutcome {
                meta: ProbeMetadata {
                    final_url: resp.final_url.clone(),
                    filename,
                    mime,
                    protocol,
                    total_bytes,
                    validator,
                    supports_range_206: false,
                    resumable: false,
                    can_segment: false,
                    identity,
                },
                prefetched_response: Some(resp),
            })
        }
        StatusCode::RANGE_NOT_SATISFIABLE => {
            // Check for empty file (`Content-Range: bytes */0`).
            let unsatisfied = resp
                .headers
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range);

            if matches!(unsatisfied, Some(ContentRange::Unsatisfied { total: 0 })) {
                let validator = extract_strong_validator(&resp.headers, meta.expected_sha256);
                let filename = resolve_filename(
                    meta.explicit_filename.as_deref(),
                    resp.headers.get(CONTENT_DISPOSITION),
                    &resp.final_url,
                );
                let mime = parse_mime(&resp.headers);
                let protocol = protocol_label(resp.version).to_string();
                let identity =
                    build_resource_identity(&resp.final_url, validator.as_ref(), Some(0));
                return Ok(HttpProbeOutcome {
                    meta: ProbeMetadata {
                        final_url: resp.final_url,
                        filename,
                        mime,
                        protocol,
                        total_bytes: Some(0),
                        validator,
                        supports_range_206: false,
                        resumable: false,
                        can_segment: false,
                        identity,
                    },
                    prefetched_response: None,
                });
            }

            // Otherwise fallback to plain GET without Range header.
            let plain_req = HttpRequest {
                method: Method::GET,
                url: probe_url,
                headers: base_headers,
                body: None,
                credential_partition: meta.credential_partition,
                request_id: 3,
            };
            let plain_resp = execute_with_timeout(transport, plain_req, options.probe_timeout).await?;
            check_probe_status(&plain_resp)?;

            let total_bytes = parse_content_length(&plain_resp.headers);
            let validator = extract_strong_validator(&plain_resp.headers, meta.expected_sha256);
            let filename = resolve_filename(
                meta.explicit_filename.as_deref(),
                plain_resp.headers.get(CONTENT_DISPOSITION),
                &plain_resp.final_url,
            );
            let mime = parse_mime(&plain_resp.headers);
            let protocol = protocol_label(plain_resp.version).to_string();
            let identity =
                build_resource_identity(&plain_resp.final_url, validator.as_ref(), total_bytes);

            Ok(HttpProbeOutcome {
                meta: ProbeMetadata {
                    final_url: plain_resp.final_url.clone(),
                    filename,
                    mime,
                    protocol,
                    total_bytes,
                    validator,
                    supports_range_206: false,
                    resumable: false,
                    can_segment: false,
                    identity,
                },
                prefetched_response: Some(plain_resp),
            })
        }
        // Some CDNs (e.g. signed video edge nodes) reject `Range: bytes=0-0` or `If-Range`
        // with 400/403/501 even after HEAD returned 200 OK; fall back to plain single-stream GET.
        StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::NOT_IMPLEMENTED
            if head_info.is_some() =>
        {
            let plain_req = HttpRequest {
                method: Method::GET,
                url: probe_url,
                headers: base_headers,
                body: None,
                credential_partition: meta.credential_partition,
                request_id: 3,
            };
            let plain_resp =
                execute_with_timeout(transport, plain_req, options.probe_timeout).await?;
            check_probe_status(&plain_resp)?;

            let total_bytes = parse_content_length(&plain_resp.headers)
                .or_else(|| head_info.as_ref().and_then(|h| h.total_bytes));
            let validator = extract_strong_validator(&plain_resp.headers, meta.expected_sha256)
                .or_else(|| head_info.as_ref().and_then(|h| h.validator.clone()));
            let filename = resolve_filename(
                meta.explicit_filename.as_deref(),
                plain_resp.headers.get(CONTENT_DISPOSITION),
                &plain_resp.final_url,
            );
            let mime = parse_mime(&plain_resp.headers);
            let protocol = protocol_label(plain_resp.version).to_string();
            let identity =
                build_resource_identity(&plain_resp.final_url, validator.as_ref(), total_bytes);

            Ok(HttpProbeOutcome {
                meta: ProbeMetadata {
                    final_url: plain_resp.final_url.clone(),
                    filename,
                    mime,
                    protocol,
                    total_bytes,
                    validator,
                    supports_range_206: false,
                    resumable: false,
                    can_segment: false,
                    identity,
                },
                prefetched_response: Some(plain_resp),
            })
        }
        _ => Err(map_http_status_fault(&resp)),
    }
}

async fn execute_with_timeout(
    transport: &Arc<dyn HttpTransport>,
    req: HttpRequest,
    timeout: Duration,
) -> Result<HttpResponse, Fault> {
    tokio::time::timeout(timeout, transport.execute(req))
        .await
        .map_err(|_| Fault::new("PROBE_TIMEOUT", "HTTP probe request timed out", true))?
}

fn check_probe_status(resp: &HttpResponse) -> Result<(), Fault> {
    if resp.status.is_success() {
        Ok(())
    } else {
        Err(map_http_status_fault(resp))
    }
}

/// Maps non-2xx HTTP responses into structured, redacted `Fault` instances.
pub fn map_http_status_fault(resp: &HttpResponse) -> Fault {
    let code = resp.status.as_u16();
    match resp.status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE => {
            Fault::new(
                "AUTH_EXPIRED",
                format!("Source credentials or signed URL expired (HTTP {code})"),
                true,
            )
            .with_upstream_status(code)
        }
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            let mut fault = Fault::new(
                "RATE_LIMITED",
                format!("Origin throttled request (HTTP {code})"),
                true,
            )
            .with_upstream_status(code);
            if let Some(delay) = parse_retry_after(&resp.headers) {
                fault = fault.with_retry_ms(delay.as_millis().min(u64::MAX as u128) as u64);
            }
            fault
        }
        s if s.is_server_error() => Fault::new(
            "UPSTREAM_ERROR",
            format!("Upstream server returned HTTP {code}"),
            true,
        )
        .with_upstream_status(code),
        _ => Fault::new(
            "UPSTREAM_ERROR",
            format!("Upstream rejected request with HTTP {code}"),
            false,
        )
        .with_upstream_status(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_content_range_variants() {
        assert_eq!(
            parse_content_range("bytes 0-0/8388608"),
            Some(ContentRange::Range {
                start: 0,
                end_incl: 0,
                total: Some(8_388_608),
            })
        );
        assert_eq!(
            parse_content_range("bytes 100-199/*"),
            Some(ContentRange::Range {
                start: 100,
                end_incl: 199,
                total: None,
            })
        );
        assert_eq!(
            parse_content_range("bytes */0"),
            Some(ContentRange::Unsatisfied { total: 0 })
        );
        assert_eq!(parse_content_range("bytes 200-100/500"), None);
        assert_eq!(parse_content_range("bytes 0-500/500"), None);
    }

    #[test]
    fn reject_weak_etag_and_accept_strong_validators() {
        let mut weak_headers = HeaderMap::new();
        weak_headers.insert(ETAG, HeaderValue::from_static("W/\"weak-123\""));
        assert_eq!(extract_strong_validator(&weak_headers, None), None);

        let mut strong_headers = HeaderMap::new();
        strong_headers.insert(ETAG, HeaderValue::from_static("\"strong-abc\""));
        assert_eq!(
            extract_strong_validator(&strong_headers, None),
            Some(StrongValidator::ETag("\"strong-abc\"".to_string()))
        );

        let mut lm_headers = HeaderMap::new();
        lm_headers.insert(
            LAST_MODIFIED,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        lm_headers.insert(
            DATE,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:05 GMT"),
        );
        assert_eq!(
            extract_strong_validator(&lm_headers, None),
            Some(StrongValidator::LastModified(
                "Wed, 21 Oct 2015 07:28:00 GMT".to_string()
            ))
        );
    }

    #[test]
    fn parse_retry_after_delta_and_date() {
        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, HeaderValue::from_static("3"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(3)));

        // Past HTTP date clamps to zero.
        h.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(parse_retry_after(&h), Some(Duration::ZERO));
    }
}

//! HTTP resource probing, strong validator extraction (`ETag`, `Last-Modified`, expected SHA-256),
//! `Content-Range` / `Retry-After` parsing, and safe `206` verification before segmented fan-out.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::header::{
    CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, DATE, ETAG, HeaderValue,
    IF_RANGE, LAST_MODIFIED, RANGE, RETRY_AFTER,
};
use http::{HeaderMap, Method, StatusCode};
use pdm_core::{Fault, Op, TaskId};
use url::Url;

use crate::security::{resolve_filename, sanitize_client_headers};
use crate::transport::{HttpRequest, HttpResponse, HttpTransport, protocol_label};

/// Per-task integrity policy and origin feedback shared with the transfer runtime.
#[derive(Clone, Debug, Default)]
pub struct HttpPolicy {
    pub strict: bool,
    pub original_scope: Option<String>,
    pub confirm_sample_resume: bool,
    pub chunks: Arc<[[u8; 32]]>,
    pub profile: Arc<std::sync::Mutex<PerformanceProfile>>,
}

#[derive(Clone, Debug, Default)]
pub struct PerformanceProfile {
    pub origin: String,
    pub safe_connections: u8,
    pub h2: Option<bool>,
    pub h3: Option<bool>,
    pub rtt_ms: Option<u64>,
    pub backoff_until_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct HttpRequestMeta {
    pub policy: HttpPolicy,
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
            policy: HttpPolicy::default(),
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
    ChunkHashes([u8; 32]),
}

impl StrongValidator {
    /// Returns the value suitable for an `If-Range` HTTP request header, if applicable.
    pub fn as_if_range_value(&self) -> Option<&str> {
        match self {
            Self::ETag(tag) | Self::LastModified(tag) => Some(tag.as_str()),
            Self::ExpectedSha256(_) | Self::ChunkHashes(_) => None,
        }
    }

    /// Stable identity component for `.pdm.meta` / `Store::open` / `refresh-source` comparison.
    pub fn identity_tag(&self) -> String {
        match self {
            Self::ETag(tag) => format!("etag:{tag}"),
            Self::LastModified(lm) => format!("lm:{lm}"),
            Self::ChunkHashes(digest) => format!("chunks:{digest:02x?}"),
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

/// The sanitized headers and the first usable data stream after redirects.
pub struct HttpProbeOutcome {
    pub headers: HeaderMap,
    pub evidence: ResponseEvidence,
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
            min_segmented_bytes: 1024 * 1024,
            require_strong_validator: false,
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
    Some(target_time.duration_since(now).unwrap_or(Duration::ZERO))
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

/// Builds a deterministic resource identity binding `(origin, path, validator, total_bytes)`.
pub fn build_resource_identity(
    final_url: &Url,
    validator: Option<&StrongValidator>,
    total_bytes: Option<u64>,
) -> Vec<u8> {
    let tag = validator
        .map(StrongValidator::identity_tag)
        .unwrap_or_default();
    let path = final_url.path();
    let origin = final_url.origin().ascii_serialization();
    let grade = if validator.is_some() {
        "strong"
    } else {
        "weak"
    };
    format!(
        "http:v2|{grade}|{origin}|{}:{path}|{tag}|{total_bytes:?}",
        path.len()
    )
    .into_bytes()
}

pub(crate) fn high_risk(name: &str) -> bool {
    let decoded = percent_encoding::percent_decode_str(name).decode_utf8_lossy();
    let ext = decoded
        .trim_end_matches([' ', '.'])
        .rsplit('.')
        .next()
        .unwrap_or_default();
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe"
            | "msi"
            | "iso"
            | "img"
            | "dll"
            | "sys"
            | "cab"
            | "msix"
            | "appx"
            | "dmg"
            | "pkg"
            | "com"
            | "scr"
            | "bat"
            | "cmd"
            | "ps1"
            | "vbs"
            | "jar"
            | "apk"
            | "msixbundle"
            | "appxbundle"
            | "msp"
            | "vhd"
            | "vhdx"
    )
}

#[derive(Clone, Default)]
pub struct ResponseEvidence {
    etag: Option<HeaderValue>,
    modified: Option<HeaderValue>,
}

impl ResponseEvidence {
    pub(crate) fn observe(&mut self, headers: &HeaderMap) -> Result<(), Fault> {
        for (key, saved) in [(ETAG, &mut self.etag), (LAST_MODIFIED, &mut self.modified)] {
            for value in headers.get_all(key) {
                if saved.as_ref().is_some_and(|old| old != value) {
                    return Err(changed("Conflicting response validators"));
                }
                *saved = Some(value.clone());
            }
        }
        Ok(())
    }
}

pub(crate) fn changed(message: &str) -> Fault {
    Fault::new("SOURCE_CHANGED", message, false)
}

pub(crate) fn check_range(
    headers: &HeaderMap,
    start: u64,
    end: Option<u64>,
    total: Option<u64>,
) -> Result<u64, Fault> {
    let mut ranges = headers.get_all(CONTENT_RANGE).iter();
    let Some(ContentRange::Range {
        start: first,
        end_incl,
        total: Some(size),
    }) = ranges
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range)
    else {
        return Err(changed("Missing or invalid Content-Range"));
    };
    if ranges.next().is_some()
        || start != first
        || end_incl + 1 != end.unwrap_or(size)
        || total.is_some_and(|n| n != size)
        || headers.get_all(CONTENT_LENGTH).iter().any(|v| {
            v.to_str().ok().and_then(|n| n.parse::<u64>().ok()) != Some(end_incl + 1 - first)
        })
        || headers
            .get_all(http::header::CONTENT_ENCODING)
            .iter()
            .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(changed("Range boundaries, size or encoding changed"));
    }
    Ok(size)
}

/// An open-ended GET is also the first data stream. Strict HEAD-based probes
/// use a bounded capability check for validated resources (including resumes).
pub async fn probe_http_resource(
    transport: &Arc<dyn HttpTransport>,
    url: Url,
    meta: &HttpRequestMeta,
    options: &ProbeOptions,
) -> Result<HttpProbeOutcome, Fault> {
    let get = meta.method == Method::GET;
    let mut headers = sanitize_client_headers(&meta.headers);
    crate::security::enforce_identity_encoding(&mut headers);
    let mut target = url.clone();
    let mut head = HeaderMap::new();
    let mut evidence = ResponseEvidence::default();
    let request = |method, target: &Url, headers: HeaderMap| HttpRequest {
        method,
        url: target.clone(),
        headers,
        body: if get { None } else { meta.body.clone() },
        credential_partition: meta.credential_partition,
        request_id: 1,
    };
    if get
        && !options.skip_head
        && options.require_strong_validator
        && let Ok((resp, crossed)) = execute_with_timeout(
            transport,
            request(Method::HEAD, &target, headers.clone()),
            options.probe_timeout,
        )
        .await
    {
        if crossed {
            crate::security::strip_credentials(&mut headers);
        }
        if matches!(
            resp.status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GONE
        ) {
            return Err(map_http_status_fault(&resp));
        }
        if resp.status == StatusCode::OK {
            target = resp.final_url;
            crate::security::strip_cross_origin_headers(&mut headers, &url, &target);
            head = resp.headers;
            evidence.observe(&head)?;
        }
    }
    let head_validator = extract_strong_validator(&head, None);
    let bounded = head_validator.is_some()
        && parse_content_length(&head).is_some_and(|n| n >= options.min_segmented_bytes);
    let mut first = headers.clone();
    if get {
        first.insert(
            RANGE,
            HeaderValue::from_static(if bounded { "bytes=0-0" } else { "bytes=0-" }),
        );
        if let Some(tag) = head_validator
            .as_ref()
            .and_then(StrongValidator::as_if_range_value)
            && let Ok(value) = HeaderValue::from_str(tag)
        {
            first.insert(IF_RANGE, value);
        }
    }
    let (mut resp, mut crossed) = execute_with_timeout(
        transport,
        request(meta.method.clone(), &target, first),
        options.probe_timeout,
    )
    .await?;
    if crossed {
        crate::security::strip_credentials(&mut headers);
    }
    let empty = get
        && resp.status == StatusCode::RANGE_NOT_SATISFIABLE
        && resp
            .headers
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            == Some(ContentRange::Unsatisfied { total: 0 });
    if get
        && (matches!(
            resp.status,
            StatusCode::BAD_REQUEST | StatusCode::NOT_IMPLEMENTED
        ) || (resp.status == StatusCode::FORBIDDEN && !head.is_empty()))
    {
        (resp, crossed) = execute_with_timeout(
            transport,
            request(Method::GET, &target, headers.clone()),
            options.probe_timeout,
        )
        .await?;
        if resp.status == StatusCode::PARTIAL_CONTENT {
            return Err(changed("Unexpected partial response"));
        }
    }
    if crossed {
        crate::security::strip_credentials(&mut headers);
    }
    if !empty {
        check_probe_status(&resp)?;
    }
    crate::security::strip_cross_origin_headers(&mut headers, &target, &resp.final_url);
    let partial = resp.status == StatusCode::PARTIAL_CONTENT;
    let total_bytes = if empty {
        Some(0)
    } else if partial {
        if !get {
            return Err(changed("Unsolicited partial content"));
        }
        Some(check_range(
            &resp.headers,
            0,
            bounded.then_some(1),
            parse_content_length(&head),
        )?)
    } else {
        parse_content_length(&resp.headers).or_else(|| parse_content_length(&head))
    };
    evidence.observe(&resp.headers)?;
    let validator = if !meta.policy.chunks.is_empty() {
        use sha2::{Digest, Sha256};
        if total_bytes.map(pdm_core::chunk_count) != Some(meta.policy.chunks.len() as u64) {
            return Err(changed("Chunk digest count does not match content length"));
        }
        Some(StrongValidator::ChunkHashes(
            Sha256::digest(meta.policy.chunks.as_flattened()).into(),
        ))
    } else {
        extract_strong_validator(&resp.headers, meta.expected_sha256).or(head_validator)
    };
    let disposition = resp
        .headers
        .get(CONTENT_DISPOSITION)
        .or_else(|| head.get(CONTENT_DISPOSITION));
    let filename = resolve_filename(
        meta.explicit_filename.as_deref(),
        disposition,
        &resp.final_url,
    );
    let strict = options.require_strong_validator
        || meta.policy.strict
        || high_risk(&filename)
        || high_risk(url.path())
        || high_risk(resp.final_url.path())
        || high_risk(&resolve_filename(None, disposition, &resp.final_url));
    let resumable = partial && (validator.is_some() || !strict);
    let can_segment = resumable && total_bytes.is_some_and(|n| n >= options.min_segmented_bytes);
    let identity = build_resource_identity(&resp.final_url, validator.as_ref(), total_bytes);
    let info = ProbeMetadata {
        final_url: resp.final_url.clone(),
        filename,
        total_bytes,
        validator,
        identity,
        mime: parse_mime(&resp.headers).or_else(|| parse_mime(&head)),
        protocol: protocol_label(resp.version).into(),
        supports_range_206: partial,
        resumable,
        can_segment,
    };
    let prefetched_response = if empty {
        None
    } else if partial && bounded {
        let mut n = 0;
        while let Some(data) = resp.body.next_chunk().await? {
            n += data.len();
            if n > 1 {
                return Err(changed("Oversized probe body"));
            }
        }
        if n != 1 {
            return Err(changed("Short probe body"));
        }
        None
    } else {
        Some(resp)
    };
    Ok(HttpProbeOutcome {
        meta: info,
        prefetched_response,
        headers,
        evidence,
    })
}

async fn execute_with_timeout(
    transport: &Arc<dyn HttpTransport>,
    req: HttpRequest,
    timeout: Duration,
) -> Result<(HttpResponse, bool), Fault> {
    tokio::time::timeout(timeout, transport.execute_probe(req))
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
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE => Fault::new(
            "AUTH_EXPIRED",
            format!("Source credentials or signed URL expired (HTTP {code})"),
            true,
        )
        .with_upstream_status(code),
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

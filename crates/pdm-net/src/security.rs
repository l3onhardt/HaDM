//! SSRF protection, client header allowlist, cross-origin redirect stripping,
//! and RFC 5987 `Content-Disposition` / Windows-safe filename sanitization.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use http::header::{
    ACCEPT, ACCEPT_ENCODING, ACCEPT_LANGUAGE, AUTHORIZATION, CONNECTION, CONTENT_LENGTH,
    CONTENT_TYPE, COOKIE, HOST, HeaderName, HeaderValue, IF_RANGE, ORIGIN, PROXY_AUTHORIZATION,
    RANGE, REFERER, TE, TRANSFER_ENCODING, UPGRADE, USER_AGENT,
};
use http::HeaderMap;
use pdm_core::Fault;
use percent_encoding::percent_decode_str;
use url::{Host, Url};

/// Allowlisted client-supplied HTTP headers (per `docs/architecture.md` §5.4 & `protocol-and-ipc.md`).
pub const CLIENT_HEADER_ALLOWLIST: &[HeaderName] = &[
    COOKIE,
    AUTHORIZATION,
    REFERER,
    ORIGIN,
    USER_AGENT,
    ACCEPT,
    ACCEPT_LANGUAGE,
    CONTENT_TYPE,
];

/// Returns `true` if `name` is an allowlisted client-supplied header (including `Sec-CH-UA*` client hints).
pub fn is_allowed_client_header(name: &HeaderName) -> bool {
    CLIENT_HEADER_ALLOWLIST.contains(name)
        || matches!(
            name.as_str(),
            "sec-ch-ua" | "sec-ch-ua-mobile" | "sec-ch-ua-platform"
        )
}

/// Engine-owned headers that are strictly stripped from client-supplied headers.
pub const ENGINE_OWNED_HEADERS: &[HeaderName] = &[
    HOST,
    RANGE,
    IF_RANGE,
    ACCEPT_ENCODING,
    CONNECTION,
    CONTENT_LENGTH,
    TRANSFER_ENCODING,
    TE,
    UPGRADE,
    PROXY_AUTHORIZATION,
];

/// Policy controlling SSRF target IP/host filtering on initial requests and redirect hops.
#[derive(Clone, Debug)]
pub struct SsrfPolicy {
    /// Block loopback, link-local, RFC 1918 private, CGNAT, and multicast addresses.
    pub block_private_networks: bool,
    /// Optional explicit host allowlist (lowercased) permitted even when `block_private_networks` is true.
    pub allowed_private_hosts: HashSet<String>,
}

impl Default for SsrfPolicy {
    fn default() -> Self {
        Self::strict()
    }
}

impl SsrfPolicy {
    /// Production default: blocks all private, loopback, link-local, and metadata addresses.
    pub fn strict() -> Self {
        Self {
            block_private_networks: true,
            allowed_private_hosts: HashSet::new(),
        }
    }

    /// Permits loopback and private network targets (for explicit user LAN rules or local tests).
    pub fn allow_private() -> Self {
        Self {
            block_private_networks: false,
            allowed_private_hosts: HashSet::new(),
        }
    }

    /// Adds an explicitly allowed LAN/local hostname (case-insensitive).
    pub fn with_allowed_host(mut self, host: impl Into<String>) -> Self {
        self.allowed_private_hosts
            .insert(host.into().to_ascii_lowercase());
        self
    }

    /// Validates scheme (`http`/`https`) and checks literal IP/hostname synchronously.
    pub fn validate_url_static(&self, url: &Url) -> Result<(), Fault> {
        match url.scheme() {
            "http" | "https" => {}
            other => {
                return Err(Fault::new(
                    "UNSUPPORTED_SOURCE",
                    format!("Unsupported URI scheme: {other}"),
                    false,
                ));
            }
        }

        let Some(host) = url.host() else {
            return Err(Fault::new(
                "UNSUPPORTED_SOURCE",
                "URL is missing a host",
                false,
            ));
        };

        if !self.block_private_networks {
            return Ok(());
        }

        let host_str = url.host_str().unwrap_or_default().to_ascii_lowercase();
        if self.allowed_private_hosts.contains(&host_str) {
            return Ok(());
        }

        match host {
            Host::Ipv4(ip) => {
                if is_blocked_ipv4(ip) {
                    return Err(Fault::new(
                        "ORIGIN_REJECTED",
                        "Target IPv4 address is blocked by SSRF policy",
                        false,
                    ));
                }
            }
            Host::Ipv6(ip) => {
                if is_blocked_ipv6(ip) {
                    return Err(Fault::new(
                        "ORIGIN_REJECTED",
                        "Target IPv6 address is blocked by SSRF policy",
                        false,
                    ));
                }
            }
            Host::Domain(domain) => {
                let lower = domain.trim_end_matches('.').to_ascii_lowercase();
                if !public_hostname(&lower) {
                    return Err(Fault::new(
                        "ORIGIN_REJECTED",
                        "Target hostname is blocked by SSRF policy",
                        false,
                    ));
                }
            }
        }

        Ok(())
    }

    /// Validates URL scheme, static host rules, and DNS-resolved IP addresses against SSRF policy.
    pub async fn validate_url(&self, url: &Url) -> Result<(), Fault> {
        self.validate_url_static(url)?;

        if !self.block_private_networks {
            return Ok(());
        }

        let host_str = url.host_str().unwrap_or_default().to_ascii_lowercase();
        if self.allowed_private_hosts.contains(&host_str) {
            return Ok(());
        }

        // Literal IPs were already verified by `validate_url_static`.
        if matches!(url.host(), Some(Host::Ipv4(_)) | Some(Host::Ipv6(_))) {
            return Ok(());
        }

        let port = url.port_or_known_default().unwrap_or(80);
        let addrs = tokio::net::lookup_host((host_str.as_str(), port))
            .await
            .map_err(|err| {
                Fault::new(
                    "DNS_FAILED",
                    format!("DNS lookup failed for origin: {err}"),
                    true,
                )
            })?;

        let mut saw_any = false;
        for addr in addrs {
            saw_any = true;
            if blocked_resolution(&host_str, addr.ip()) {
                return Err(Fault::new(
                    "ORIGIN_REJECTED",
                    "DNS resolved to a private or loopback IP blocked by SSRF policy",
                    false,
                ));
            }
        }

        if !saw_any {
            return Err(Fault::new(
                "DNS_FAILED",
                "DNS lookup returned no addresses",
                true,
            ));
        }

        Ok(())
    }
}

fn public_hostname(name: &str) -> bool {
    name.contains('.')
        && name.split('.').all(|label| !label.is_empty())
        && ![".localhost", ".local", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

/// Benchmark addresses are valid only as synthetic answers for public DNS names.
pub(crate) fn blocked_resolution(host: &str, ip: IpAddr) -> bool {
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    if let IpAddr::V4(v4) = ip
        && matches!(v4.octets(), [198, 18 | 19, _, _])
        && matches!(Host::parse(&name), Ok(Host::Domain(_)))
        && public_hostname(&name)
    {
        return false;
    }
    is_blocked_ip(ip)
}

/// Checks whether an `IpAddr` is loopback, private, link-local, CGNAT, multicast, or unspecified.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
        || a == 0
        // Carrier-grade NAT 100.64.0.0/10
        || (a == 100 && (64..=127).contains(&b))
        // IETF protocol assignments / benchmarking 192.0.0.0/24, 198.18.0.0/15
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        // Reserved 240.0.0.0/4
        || a >= 240
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(mapped);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local addresses fc00::/7
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (seg0 & 0xffc0) == 0xfe80
        // Site-local deprecated fec0::/10
        || (seg0 & 0xffc0) == 0xfec0
        // Documentation 2001:db8::/32
        || (seg0 == 0x2001 && ip.segments()[1] == 0x0db8)
}

/// Filters client-supplied headers strictly through the PDM allowlist and strips engine-owned headers.
pub fn sanitize_client_headers(raw: &HeaderMap) -> HeaderMap {
    let mut clean = HeaderMap::new();
    for (name, value) in raw {
        if ENGINE_OWNED_HEADERS.contains(name) {
            continue;
        }
        if !is_allowed_client_header(name) {
            continue;
        }
        // Reject any control chars other than HTAB inside header values.
        if value
            .as_bytes()
            .iter()
            .any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
        {
            continue;
        }
        clean.append(name.clone(), value.clone());
    }
    clean
}

/// Returns `true` if `a` and `b` share identical `(scheme, host, effective_port)`.
pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .map(|h| h.to_ascii_lowercase())
            .as_deref()
            == b.host_str().map(|h| h.to_ascii_lowercase()).as_deref()
        && a.port_or_known_default() == b.port_or_known_default()
}

pub(crate) fn strip_credentials(headers: &mut HeaderMap) {
    headers.remove(AUTHORIZATION);
    headers.remove(COOKIE);
    headers.remove(PROXY_AUTHORIZATION);
}

/// Strips sensitive authentication/cookie headers when redirecting across origins,
/// and strips `Referer` when downgrading `https://` -> `http://`.
pub fn strip_cross_origin_headers(headers: &mut HeaderMap, from: &Url, to: &Url) {
    if !same_origin(from, to) {
        strip_credentials(headers);
    }
    if from.scheme().eq_ignore_ascii_case("https") && to.scheme().eq_ignore_ascii_case("http") {
        headers.remove(REFERER);
    }
}

/// Inserts `Accept-Encoding: identity` so servers never apply transparent compression
/// that breaks byte-accurate `Range` offsets.
pub fn enforce_identity_encoding(headers: &mut HeaderMap) {
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
}

/// Extracts and sanitizes a filename from `Content-Disposition` (RFC 5987 `filename*` first,
/// then `filename=`), falling back to the final URL path segment or `"download.bin"`.
pub fn resolve_filename(
    explicit_filename: Option<&str>,
    content_disposition: Option<&HeaderValue>,
    final_url: &Url,
) -> String {
    if let Some(name) = explicit_filename
        && let Some(sanitized) = sanitize_filename(name)
    {
        return sanitized;
    }

    if let Some(cd) = content_disposition
        && let Ok(cd_str) = cd.to_str()
        && let Some(parsed) = parse_content_disposition_filename(cd_str)
        && let Some(sanitized) = sanitize_filename(&parsed)
    {
        return sanitized;
    }

    if let Some(segments) = final_url.path_segments()
        && let Some(last) = segments.rev().find(|s| !s.is_empty())
    {
        let decoded = percent_decode_str(last).decode_utf8_lossy();
        if let Some(sanitized) = sanitize_filename(&decoded) {
            return sanitized;
        }
    }

    "download.bin".to_string()
}

/// Parses a `Content-Disposition` header value, preferring RFC 5987 `filename*=` over `filename=`.
pub fn parse_content_disposition_filename(header: &str) -> Option<String> {
    let mut filename_star: Option<String> = None;
    let mut filename_plain: Option<String> = None;

    for param in split_header_params(header).into_iter().skip(1) {
        let Some((raw_key, raw_val)) = param.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();

        if key == "filename*" {
            if let Some(decoded) = decode_rfc5987_ext_value(val) {
                filename_star = Some(decoded);
            }
        } else if key == "filename" && filename_plain.is_none() {
            let unquoted = unquote_http_string(val);
            if !unquoted.is_empty() {
                filename_plain = Some(unquoted);
            }
        }
    }

    filename_star.or(filename_plain)
}

fn split_header_params(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0;

    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                out.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= s.len() {
        out.push(&s[start..]);
    }
    out
}

fn unquote_http_string(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn decode_rfc5987_ext_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    let (charset, rest) = trimmed.split_once('\'')?;
    let (_lang, encoded) = rest.split_once('\'')?;
    if !charset.eq_ignore_ascii_case("utf-8")
        && !charset.eq_ignore_ascii_case("utf8")
        && !charset.eq_ignore_ascii_case("iso-8859-1")
    {
        return None;
    }
    let decoded_bytes: Vec<u8> = percent_decode_str(encoded).collect();
    if charset.eq_ignore_ascii_case("iso-8859-1") {
        let s: String = decoded_bytes.into_iter().map(char::from).collect();
        (!s.is_empty()).then_some(s)
    } else {
        let s = String::from_utf8_lossy(&decoded_bytes).into_owned();
        (!s.is_empty()).then_some(s)
    }
}

/// Sanitizes an untrusted filename for Windows/POSIX safety: strips paths, control characters,
/// forbidden Windows characters, trailing dots/spaces, reserved Win32 device names, and clamps length.
pub fn sanitize_filename(raw: &str) -> Option<String> {
    // Take only the leaf component across both `/` and `\`.
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut cleaned = String::with_capacity(leaf.len());

    for ch in leaf.chars() {
        if ch == '\0' || ch.is_control() {
            continue;
        }
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }

    let mut result = if is_windows_reserved_name(&trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed
    };

    // Enforce <= 255 UTF-8 bytes while preserving extension if possible.
    if result.len() > 255 {
        result = truncate_filename_preserving_ext(&result, 255);
    }

    (!result.is_empty()).then_some(result)
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn truncate_filename_preserving_ext(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !ext.is_empty()
        && ext.len() + 1 < max_bytes
    {
        let budget = max_bytes - ext.len() - 1;
        let mut end = 0;
        for (idx, ch) in stem.char_indices() {
            if idx + ch.len_utf8() > budget {
                break;
            }
            end = idx + ch.len_utf8();
        }
        return format!("{}.{ext}", &stem[..end]);
    }
    let mut end = 0;
    for (idx, ch) in name.char_indices() {
        if idx + ch.len_utf8() > max_bytes {
            break;
        }
        end = idx + ch.len_utf8();
    }
    name[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_blocks_private_and_mapped_ipv6() {
        let policy = SsrfPolicy::strict();
        for blocked in [
            "http://127.0.0.1/file.bin",
            "http://10.0.0.1/file.bin",
            "http://172.16.5.4/file.bin",
            "http://192.168.1.1/file.bin",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/file.bin",
            "http://[::ffff:127.0.0.1]/file.bin",
            "http://localhost:8080/file.bin",
            "file:///C:/Windows/System32/drivers/etc/hosts",
        ] {
            let url = Url::parse(blocked).expect("valid url");
            assert!(
                policy.validate_url_static(&url).is_err(),
                "expected SSRF block for {blocked}"
            );
        }

        let public = Url::parse("https://93.184.216.34/archive.tar.gz").unwrap();
        assert!(policy.validate_url_static(&public).is_ok());
    }

    #[test]
    fn header_allowlist_and_cross_origin_stripping() {
        let mut raw = HeaderMap::new();
        raw.insert(COOKIE, HeaderValue::from_static("sid=abc"));
        raw.insert(AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
        raw.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        raw.insert(REFERER, HeaderValue::from_static("https://a.example/page"));
        raw.insert(RANGE, HeaderValue::from_static("bytes=0-10"));
        raw.insert(
            HeaderName::from_static("x-custom-drop"),
            HeaderValue::from_static("no"),
        );

        let mut clean = sanitize_client_headers(&raw);
        assert!(clean.contains_key(COOKIE));
        assert!(clean.contains_key(AUTHORIZATION));
        assert!(clean.contains_key(CONTENT_TYPE));
        assert!(!clean.contains_key(RANGE));
        assert!(!clean.contains_key("x-custom-drop"));

        let from = Url::parse("https://a.example/dl").unwrap();
        let to_other = Url::parse("http://b.example/cdn/dl").unwrap();
        strip_cross_origin_headers(&mut clean, &from, &to_other);
        assert!(!clean.contains_key(AUTHORIZATION));
        assert!(!clean.contains_key(COOKIE));
        assert!(!clean.contains_key(REFERER)); // https -> http downgrade
        assert!(clean.contains_key(CONTENT_TYPE));
    }

    #[test]
    fn rfc5987_and_windows_filename_sanitization() {
        let cd = HeaderValue::from_static(
            "attachment; filename=\"fallback.zip\"; filename*=UTF-8''%E6%B5%8B%E8%AF%95%20file.zip",
        );
        let url = Url::parse("https://cdn.example.com/path/ignored.bin").unwrap();
        assert_eq!(resolve_filename(None, Some(&cd), &url), "测试 file.zip");

        assert_eq!(
            sanitize_filename("../../evil\\CON.txt").as_deref(),
            Some("_CON.txt")
        );
        assert_eq!(
            sanitize_filename("report:2026?.pdf... ").as_deref(),
            Some("report_2026_.pdf")
        );
    }
}

#[test]
fn fake_ip_requires_a_public_dns_name() {
    let policy = SsrfPolicy::strict();
    for host in ["video.twimg.com", "rr1---sn-a.googlevideo.com"] {
        policy
            .validate_url_static(&Url::parse(&format!("https://{host}/")).unwrap())
            .unwrap();
        assert!(!blocked_resolution(host, "198.18.1.74".parse().unwrap()));
        assert!(!blocked_resolution(host, "198.19.255.255".parse().unwrap()));
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "169.254.169.254",
            "192.168.1.1",
            "::1",
        ] {
            assert!(blocked_resolution(host, ip.parse().unwrap()));
        }
    }
    for host in [
        "198.18.1.74",
        "198.19.0.1",
        "127.0.0.1",
        "192.168.1.1",
        "10.0.0.1",
        "172.31.0.1",
        "169.254.169.254",
        "[::1]",
        "[::ffff:127.0.0.1]",
        "localhost.",
        "test.local",
    ] {
        assert!(
            policy
                .validate_url_static(&Url::parse(&format!("http://{host}/")).unwrap())
                .is_err()
        );
    }
}

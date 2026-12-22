use std::net::IpAddr;

use chrono::{Datelike, Local, Timelike};
use pdm_ipc::{RuleMatch, RulesConfig, WireCategory};
use unicode_normalization::UnicodeNormalization;
use url::Url;

/// Normalizes a hostname to lowercase IDNA ASCII without trailing dot.
pub fn normalize_host(host: &str) -> Option<String> {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    idna::domain_to_ascii(trimmed)
        .ok()
        .map(|s| s.to_ascii_lowercase())
}

/// Checks whether `target_host` matches a `RuleMatch.site` pattern (`example.com` or `*.example.com`).
pub fn site_matches(pattern: &str, target_host: &str) -> bool {
    let Some(host) = normalize_host(target_host) else {
        return false;
    };
    let pat = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    if let Some(suffix) = pat.strip_prefix("*.") {
        let Some(norm_suffix) = normalize_host(suffix) else {
            return false;
        };
        host.len() > norm_suffix.len() + 1
            && host.ends_with(&norm_suffix)
            && host.as_bytes()[host.len() - norm_suffix.len() - 1] == b'.'
    } else {
        normalize_host(&pat).is_some_and(|p| p == host)
    }
}

/// Checks whether a MIME type matches a rule pattern (`video/*` or exact `application/zip`).
pub fn mime_matches(pattern: &str, actual_mime: &str) -> bool {
    let pat = pattern
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let act = actual_mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if let Some(prefix) = pat.strip_suffix("/*") {
        act.starts_with(prefix) && act.as_bytes().get(prefix.len()) == Some(&b'/')
    } else {
        !pat.is_empty() && pat == act
    }
}

pub fn rule_match_applies(
    m: &RuleMatch,
    host: Option<&str>,
    mime: Option<&str>,
    extension: Option<&str>,
) -> bool {
    if let Some(site) = m.site.as_deref() {
        let Some(h) = host else {
            return false;
        };
        if !site_matches(site, h) {
            return false;
        }
    }
    if let Some(pat) = m.mime.as_deref() {
        let Some(actual) = mime else {
            return false;
        };
        if !mime_matches(pat, actual) {
            return false;
        }
    }
    if let Some(ext) = m.extension.as_deref() {
        let Some(actual) = extension else {
            return false;
        };
        if !actual
            .trim_start_matches('.')
            .eq_ignore_ascii_case(ext.trim_start_matches('.'))
        {
            return false;
        }
    }
    true
}

/// Evaluates ordered category rules with sensible MIME/extension fallbacks.
pub fn resolve_category(
    rules: &RulesConfig,
    host: Option<&str>,
    mime: Option<&str>,
    filename: &str,
) -> WireCategory {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase());
    for rule in &rules.categories {
        if rule_match_applies(&rule.rule_match, host, mime, ext.as_deref()) {
            return rule.category;
        }
    }
    if let Some(m) = mime {
        let lower = m.to_ascii_lowercase();
        if lower.starts_with("video/") || lower.contains("mpegurl") || lower.contains("dash+xml") {
            return WireCategory::Video;
        }
        if lower.starts_with("audio/") {
            return WireCategory::Audio;
        }
        if lower.starts_with("image/") {
            return WireCategory::Images;
        }
        if lower.contains("pdf") || lower.contains("document") || lower.starts_with("text/") {
            return WireCategory::Documents;
        }
        if lower.contains("zip")
            || lower.contains("tar")
            || lower.contains("gzip")
            || lower.contains("rar")
            || lower.contains("7z")
        {
            return WireCategory::Archives;
        }
    }
    crate::destination::EXTENSIONS
        .iter()
        .find(|(_, list)| {
            ext.as_ref()
                .is_some_and(|e| list.split_whitespace().any(|x| x == e))
        })
        .map(|(c, _)| *c)
        .unwrap_or(WireCategory::Other)
}

/// Resolves the active speed limit from manual limit + local-time schedules (lowest wins).
pub fn effective_speed_limit(
    rules: &RulesConfig,
    manual_enabled: bool,
    manual_limit_bps: Option<u64>,
) -> Option<u64> {
    let mut best = if manual_enabled {
        manual_limit_bps
    } else {
        None
    };
    let now = Local::now();
    let iso_day = now.weekday().number_from_monday() as u8; // 1..=7
    let minute = (now.hour() * 60 + now.minute()) as u16;
    for sched in &rules.schedules {
        if sched.days.contains(&iso_day) && minute >= sched.start_min && minute < sched.end_min {
            best = Some(match best {
                Some(cur) => cur.min(sched.limit_bps),
                None => sched.limit_bps,
            });
        }
    }
    best
}

/// Builds the NFKC + lowercase search key used for multilingual literal search.
pub fn build_search_key(filename: &str, host: Option<&str>, category: WireCategory) -> String {
    let cat = match category {
        WireCategory::Documents => "documents",
        WireCategory::Video => "video",
        WireCategory::Audio => "audio",
        WireCategory::Archives => "archives",
        WireCategory::Software => "software",
        WireCategory::Images => "images",
        WireCategory::Other => "other",
    };
    let raw = format!("{} {} {}", filename, host.unwrap_or(""), cat);
    raw.nfkc().collect::<String>().to_lowercase()
}

/// Redacts query string, fragment, userinfo, and deep paths for safe storage/display.
pub fn redact_display_url(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw).ok()?;
    let host = parsed.host_str()?;
    let port_suffix = parsed
        .port()
        .map(|p| format!(":{p}"))
        .unwrap_or_default();
    let last_seg = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty());
    match last_seg {
        Some(seg) => Some(format!("{}://{}{}/…/{}", parsed.scheme(), host, port_suffix, seg)),
        None => Some(format!("{}://{}{}/", parsed.scheme(), host, port_suffix)),
    }
}

/// Sanitizes an untrusted filename for Windows 11 safety (stripping illegal chars, ADS, reserved devices).
pub fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    let mut cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect();
    cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return "download.bin".to_string();
    }
    let stem = cleaned
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    let is_reserved = matches!(
        stem.as_str(),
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
    );
    if is_reserved {
        cleaned.insert(0, '_');
    }
    if cleaned.len() > 200 {
        let suffix = cleaned
            .rfind('.')
            .filter(|&i| i > 0 && cleaned.len() - i <= 196)
            .map(|i| cleaned[i..].to_owned())
            .unwrap_or_default();
        cleaned.truncate(cleaned.floor_char_boundary(200 - suffix.len()));
        cleaned.truncate(cleaned.trim_end_matches(['.', ' ']).len());
        cleaned.push_str(&suffix);
    }
    cleaned
}

/// Validates browser-originated URLs against SSRF / local scheme attacks (`docs/protocol-and-ipc.md` §5.3).
pub fn validate_browser_url(raw: &str) -> Result<Url, &'static str> {
    let parsed = Url::parse(raw).map_err(|_| "invalid URL")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("browser downloads only allow http and https");
    }
    let host = parsed.host_str().ok_or("URL missing host")?;
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if (!lower.contains('.') && !lower.starts_with('['))
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".home.arpa")
    {
        return Err("loopback or local hostname blocked for browser source");
    }
    let ip_str = lower.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = ip_str.parse::<IpAddr>() {
        let blocked = match ip.to_canonical() {
            IpAddr::V4(v4) => {
                matches!(v4.octets(), [198, 18 | 19, _, _])
                    || v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
                    || v4.is_multicast()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 ULA
                    || (v6.segments()[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
            }
        };
        if blocked {
            return Err("private or loopback IP blocked for browser source");
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_matching_exact_and_subdomain() {
        assert!(site_matches("example.com", "EXAMPLE.COM."));
        assert!(!site_matches("example.com", "cdn.example.com"));
        assert!(site_matches("*.example.com", "cdn.example.com"));
        assert!(!site_matches("*.example.com", "example.com"));
    }

    #[test]
    fn browser_ssrf_blocks_loopback_and_private() {
        assert!(validate_browser_url("https://cdn.example.com/file.zip").is_ok());
        assert!(validate_browser_url("http://127.0.0.1:8080/secret").is_err());
        assert!(validate_browser_url("http://192.168.1.1/router").is_err());
        assert!(validate_browser_url("file:///C:/Windows/System32").is_err());
        for host in [
            "198.18.1.74",
            "198.19.255.255",
            "[::ffff:198.18.0.1]",
            "localhost.",
            "x.local.",
            "169.254.169.254",
        ] {
            assert!(validate_browser_url(&format!("https://{host}/")).is_err());
        }
    }

    #[test]
    fn chinese_title_keeps_extension() {
        let result = sanitize_filename(&format!("{}.mp4", "中文标题🎵".repeat(60)));
        assert!(result.len() <= 200 && result.ends_with(".mp4"));
    }
    #[test]
    fn filename_sanitization_strips_reserved_and_ads() {
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("foo:bar.exe"), "foo");
        assert_eq!(sanitize_filename("../evil\\name?.zip"), "name.zip");
    }
}

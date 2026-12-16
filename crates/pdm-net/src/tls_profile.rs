//! Browser TLS 1.3/1.2 + HTTP/2 fingerprint profiles (`pdm_core::TlsProfile`)
//! and coherent, non-overwriting default browser headers.

use std::sync::Arc;

use http::header::{ACCEPT, ACCEPT_LANGUAGE, HeaderName, HeaderValue, USER_AGENT};
use http::HeaderMap;
use pdm_core::{Fault, TlsProfile};
use rustls::client::Resumption;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore, SupportedCipherSuite};

/// Per-profile HTTP/2 connection & flow-control parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Http2Profile {
    pub initial_stream_window_size: u32,
    pub initial_connection_window_size: u32,
    pub max_frame_size: u32,
    pub adaptive_window: bool,
}

/// Returns browser-realistic HTTP/2 framing & flow-control parameters for `profile`.
pub fn http2_profile_for(profile: TlsProfile) -> Http2Profile {
    match profile {
        TlsProfile::Native => Http2Profile {
            initial_stream_window_size: 2 * 1024 * 1024,
            initial_connection_window_size: 8 * 1024 * 1024,
            max_frame_size: 16_384,
            adaptive_window: true,
        },
        TlsProfile::Chrome131 | TlsProfile::Edge131 => Http2Profile {
            // Chromium 131 default HTTP/2 initial windows (6 MiB stream / 15 MiB conn).
            initial_stream_window_size: 6_291_456,
            initial_connection_window_size: 15_728_640,
            max_frame_size: 16_384,
            adaptive_window: false,
        },
        TlsProfile::Safari18 => Http2Profile {
            // Safari 18 WebKit HTTP/2 initial windows (4 MiB stream / 10 MiB conn).
            initial_stream_window_size: 4_194_304,
            initial_connection_window_size: 10_485_760,
            max_frame_size: 16_384,
            adaptive_window: false,
        },
    }
}

/// Builds a `rustls::ClientConfig` tailored to `profile` with native OS root certificates,
/// optional additional DER root certificates (for local test fixtures), explicit ALPN protocols,
/// SNI enabled, and in-memory TLS session resumption.
#[allow(deprecated)] // Workspace pins rustls `ring` provider (no cmake/nasm for aws-lc-rs).
pub fn build_rustls_client_config(
    profile: TlsProfile,
    alpn_protocols: Vec<Vec<u8>>,
    extra_root_certs_der: &[Vec<u8>],
) -> Result<ClientConfig, Fault> {
    let mut root_store = RootCertStore::empty();

    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = root_store.add(cert);
    }
    for der in extra_root_certs_der {
        root_store
            .add(CertificateDer::from(der.clone()))
            .map_err(|err| {
                Fault::new(
                    "TLS_FAILED",
                    format!("Invalid custom root certificate DER: {err}"),
                    false,
                )
            })?;
    }

    let mut provider: CryptoProvider = rustls::crypto::ring::default_provider();
    provider.cipher_suites = cipher_suites_for(profile);

    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|err| {
            Fault::new(
                "TLS_FAILED",
                format!("Failed to configure TLS protocol versions: {err}"),
                false,
            )
        })?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    config.alpn_protocols = alpn_protocols;
    config.enable_sni = true;
    config.resumption = Resumption::in_memory_sessions(256);
    Ok(config)
}

#[allow(deprecated)]
fn cipher_suites_for(profile: TlsProfile) -> Vec<SupportedCipherSuite> {
    use rustls::crypto::ring::cipher_suite as cs;

    match profile {
        TlsProfile::Native => rustls::crypto::ring::ALL_CIPHER_SUITES.to_vec(),
        TlsProfile::Chrome131 | TlsProfile::Edge131 => vec![
            cs::TLS13_AES_128_GCM_SHA256,
            cs::TLS13_AES_256_GCM_SHA384,
            cs::TLS13_CHACHA20_POLY1305_SHA256,
            cs::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            cs::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            cs::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            cs::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            cs::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            cs::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        ],
        TlsProfile::Safari18 => vec![
            cs::TLS13_AES_128_GCM_SHA256,
            cs::TLS13_AES_256_GCM_SHA384,
            cs::TLS13_CHACHA20_POLY1305_SHA256,
            cs::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            cs::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            cs::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            cs::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            cs::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            cs::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        ],
    }
}

/// Applies coherent browser default headers (`User-Agent`, `Sec-CH-UA*`, `Accept`, `Accept-Language`)
/// strictly for headers NOT already supplied by the caller or browser extension.
pub fn apply_profile_default_headers(
    headers: &mut HeaderMap,
    profile: TlsProfile,
    native_user_agent: &str,
) {
    match profile {
        TlsProfile::Native => {
            if !headers.contains_key(USER_AGENT)
                && let Ok(ua) = HeaderValue::from_str(native_user_agent)
            {
                headers.insert(USER_AGENT, ua);
            }
            if !headers.contains_key(ACCEPT) {
                headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
            }
        }
        TlsProfile::Chrome131 => {
            insert_if_missing(
                headers,
                USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            );
            insert_if_missing(
                headers,
                HeaderName::from_static("sec-ch-ua"),
                "\"Google Chrome\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"",
            );
            insert_if_missing(headers, HeaderName::from_static("sec-ch-ua-mobile"), "?0");
            insert_if_missing(
                headers,
                HeaderName::from_static("sec-ch-ua-platform"),
                "\"Windows\"",
            );
            insert_if_missing(headers, ACCEPT, "*/*");
            insert_if_missing(headers, ACCEPT_LANGUAGE, "en-US,en;q=0.9");
        }
        TlsProfile::Edge131 => {
            insert_if_missing(
                headers,
                USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0",
            );
            insert_if_missing(
                headers,
                HeaderName::from_static("sec-ch-ua"),
                "\"Microsoft Edge\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"",
            );
            insert_if_missing(headers, HeaderName::from_static("sec-ch-ua-mobile"), "?0");
            insert_if_missing(
                headers,
                HeaderName::from_static("sec-ch-ua-platform"),
                "\"Windows\"",
            );
            insert_if_missing(headers, ACCEPT, "*/*");
            insert_if_missing(headers, ACCEPT_LANGUAGE, "en-US,en;q=0.9");
        }
        TlsProfile::Safari18 => {
            insert_if_missing(
                headers,
                USER_AGENT,
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15",
            );
            insert_if_missing(headers, ACCEPT, "*/*");
            insert_if_missing(headers, ACCEPT_LANGUAGE, "en-US,en;q=0.9");
        }
    }
}

fn insert_if_missing(headers: &mut HeaderMap, name: HeaderName, value: &'static str) {
    if !headers.contains_key(&name) {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_profiles_synthesize_coherent_headers_without_overwriting_caller() {
        let mut h = HeaderMap::new();
        h.insert(USER_AGENT, HeaderValue::from_static("CustomExtUA/9.9"));
        apply_profile_default_headers(&mut h, TlsProfile::Chrome131, "PDM/0.1.0");

        assert_eq!(h.get(USER_AGENT).unwrap(), "CustomExtUA/9.9");
        assert!(
            h.get("sec-ch-ua")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Google Chrome")
        );
        assert_eq!(h.get("sec-ch-ua-platform").unwrap(), "\"Windows\"");

        let mut safari = HeaderMap::new();
        apply_profile_default_headers(&mut safari, TlsProfile::Safari18, "PDM/0.1.0");
        assert!(
            safari
                .get(USER_AGENT)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Safari/605.1.15")
        );
        assert!(!safari.contains_key("sec-ch-ua"));
    }

    #[test]
    fn builds_distinct_rustls_and_h2_profiles() {
        assert_eq!(
            http2_profile_for(TlsProfile::Chrome131).initial_stream_window_size,
            6_291_456
        );
        assert_eq!(
            http2_profile_for(TlsProfile::Safari18).initial_stream_window_size,
            4_194_304
        );
        assert!(http2_profile_for(TlsProfile::Native).adaptive_window);

        for profile in [
            TlsProfile::Native,
            TlsProfile::Chrome131,
            TlsProfile::Edge131,
            TlsProfile::Safari18,
        ] {
            let cfg = build_rustls_client_config(
                profile,
                vec![b"h2".to_vec(), b"http/1.1".to_vec()],
                &[],
            )
            .expect("build rustls config");
            assert_eq!(cfg.alpn_protocols.len(), 2);
            assert!(cfg.enable_sni);
        }
    }
}

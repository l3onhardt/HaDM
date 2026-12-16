//! Adaptive work-stealing HTTP/1.1+2+3 (QUIC) transport, `TlsProfile` fingerprinting,
//! RFC 7838 `Alt-Svc` discovery, AIMD `OriginGovernor`, probe & strong validator verification,
//! and `HttpEngine` implementing `pdm_core::ProtocolEngine`.

pub mod alt_svc;
pub mod engine;
pub mod governor;
mod integrity;
pub mod h3_client;
pub mod probe;
pub mod scheduler;
pub mod security;
pub mod tls_profile;
pub mod transport;

pub use alt_svc::{AltSvcCache, AltSvcDirective, AltSvcOrigin, AltSvcTarget, parse_alt_svc_h3};
pub use engine::{HttpEngine, HttpEngineConfig, HttpServices, HttpSession};
pub use governor::{OriginGovernor, OriginGovernorConfig, OriginKey, OriginPermit, ThrottleDecision};
pub use h3_client::Http3Client;
pub use probe::{
    ContentRange, HttpProbeOutcome, HttpRequestMeta, ProbeMetadata, ProbeOptions,
    RequestContextProvider, StrongValidator, build_resource_identity, extract_strong_validator,
    map_http_status_fault, parse_content_range, parse_retry_after, probe_http_resource,
};
pub use scheduler::{
    LeaseIssue, RangeScheduler, RequestLease, SchedulerConfig, StealEvent, WorkerPlan,
};
pub use security::{
    CLIENT_HEADER_ALLOWLIST, ENGINE_OWNED_HEADERS, SsrfPolicy, enforce_identity_encoding,
    is_blocked_ip, parse_content_disposition_filename, resolve_filename, same_origin,
    sanitize_client_headers, sanitize_filename, strip_cross_origin_headers,
};
pub use tls_profile::{
    Http2Profile, apply_profile_default_headers, build_rustls_client_config, http2_profile_for,
};
pub use transport::{
    EmptyHttpBody, HttpBody, HttpRequest, HttpResponse, HttpTransport, ProxyConfig,
    ReqwestTransport, ReqwestTransportConfig, protocol_label,
};

//! Versioned Local IPC v1 DTOs (REST, WebSocket, Chrome Native Messaging) and Windows Named Pipe transport.
//!
//! Feature-gated so `pdm-native-host` links only `wire` + `sync-client` (zero Tokio/Hyper/Axum).

#[cfg(feature = "async-client")]
pub mod client;
pub mod control;
pub mod discovery;
mod media;
pub use media::*;
pub mod native;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "sync-client")]
pub mod sync_client;
#[cfg(windows)]
pub mod win_job;
pub mod win_security;
pub mod wire;
pub mod ws;

pub use control::{
    MAX_CONTROL_FRAME_BYTES, TransferCommand, TransferEvent, TransferHandshake, TransferIntent,
    TransferOutcome,
};

pub use discovery::{RuntimeDiscovery, default_runtime_dir, lock_file_path, runtime_file_path};
pub use native::{
    AcceptedHandoffState, BrowserCreateItem, BrowserCreateRequest, BrowserCreateResult,
    BrowserMediaRequest, BrowserMediaResult, BrowserOpenUiRequest, BrowserOpenUiResult,
    BrowserProbeRequest, CapturePayload, DecisionPayload, HandoffPayload, HandoffState,
    HandoffStatePayload, HelloPayload, NATIVE_MAX_EXT_TO_HOST_BYTES, NATIVE_MAX_HOST_TO_EXT_BYTES,
    NATIVE_SUBPROTOCOL, NativeEvent, NativeRequest, NativeResponse, RulesAckPayload,
    RulesSyncPayload, WelcomePayload, read_native_frame, write_native_frame,
};
pub use wire::*;
pub use ws::{
    EVENTS_SUBPROTOCOL, ExtensionStatus, SnapshotPayload, SubscribePayload, SubscribeRequest,
    WsEvent, WsEventPayload,
};

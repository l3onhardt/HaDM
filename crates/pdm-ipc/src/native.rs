use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::wire::{
    EmptyObject, HttpSource, InterceptionConfig, ProbeInfo, WireError, WireManifest,
    WireMediaProtocol, WireSelection, WireSource,
};
use crate::ws::BrowserBrand;

/// WebSocket subprotocol for `/api/v1/native`.
pub const NATIVE_SUBPROTOCOL: &str = "pdm.native.v1";

/// Asymmetric Chrome Native Messaging frame caps locked in `docs/protocol-and-ipc.md` §5.1.
pub const NATIVE_MAX_EXT_TO_HOST_BYTES: usize = 1_048_576; // 1 MiB
pub const NATIVE_MAX_HOST_TO_EXT_BYTES: usize = 524_288; // 512 KiB

/// Reads a single 4-byte little-endian length-prefixed Native Messaging frame from `reader`.
/// Validates length against `max_bytes` *before* allocating payload memory.
pub fn read_native_frame<R: Read>(reader: &mut R, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = [0u8; 4];
    match reader.read(&mut prefix[..1])? {
        0 => return Ok(None),
        1 => {}
        _ => unreachable!(),
    }
    reader.read_exact(&mut prefix[1..])?;
    let len = u32::from_le_bytes(prefix) as usize;
    if len == 0 || len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native messaging frame length {len} outside 1..={max_bytes}"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// Writes a single 4-byte little-endian length-prefixed Native Messaging frame to `writer`.
pub fn write_native_frame<W: Write>(
    writer: &mut W,
    payload: &[u8],
    max_bytes: usize,
) -> io::Result<()> {
    if payload.is_empty() || payload.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "native messaging frame length {} outside 1..={max_bytes}",
                payload.len()
            ),
        ));
    }
    writer.write_all(&(payload.len() as u32).to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulesSyncPayload {
    pub rev: u64,
    pub interception: InterceptionConfig,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloPayload {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    pub profile_id: String,
    pub browser: BrowserBrand,
    pub extension_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WelcomePayload {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    pub running: bool,
    pub daemon_version: Option<String>,
    pub boot_id: Option<String>,
    pub rules: Option<RulesSyncPayload>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturePayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incognito: Option<bool>,
    pub capture_id: String,
    pub browser_download_id: u64,
    pub source: HttpSource,
    pub filename: Option<String>,
    pub size_bytes: Option<u64>,
    pub mime: Option<String>,
    pub tab_id: Option<u64>,
    pub page_origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_title: Option<String>,
    pub rules_rev: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptedHandoffState {
    Prepared,
    Committed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DecisionPayload {
    Accepted {
        accepted: bool,
        task_id: String,
        state: AcceptedHandoffState,
    },
    Rejected {
        accepted: bool,
        fallback_to_browser: bool,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<bool>,
    pub capture_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffState {
    Unknown,
    Prepared,
    Committed,
    Aborted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffStatePayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<crate::WireCategory>,
    pub state: HandoffState,
    pub task_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserProbeRequest {
    pub source: HttpSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<WireManifest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserMediaRequest {
    #[serde(default)]
    pub hint: Option<WireManifest>,
    #[serde(default)]
    pub tracks: std::collections::BTreeMap<String, BrowserTrack>,
    #[serde(default)]
    pub confirm: Option<bool>,
    pub source: HttpSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<WireSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_format: Option<WireMediaProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserTrack {
    pub url: String,
    pub backup_urls: Vec<String>,
    pub container: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserMediaResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    pub task_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserCreateItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incognito: Option<bool>,
    pub source: WireSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_origin: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserCreateMode {
    Start,
    Configure,
    Quick,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserCreateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<bool>,
    pub items: Vec<BrowserCreateItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<BrowserCreateMode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserCreateResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub draft_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<serde_json::Value>,
    pub task_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserUiView {
    Confirm,
    Engines,
    Tasks,
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserOpenUiRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<BrowserUiView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserOpenUiResult {
    pub launched: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulesAckPayload {
    pub rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum NativeRequestBody {
    #[serde(rename = "draft.retried")]
    DraftRetried { task_id: String, success: bool },
    #[serde(rename = "media.resolve.start")]
    MediaResolveStart(crate::StartMediaResolutionRequest),
    #[serde(rename = "media.resolve.status")]
    MediaResolveStatus(crate::ResolutionRef),
    #[serde(rename = "media.resolve.cancel")]
    MediaResolveCancel(crate::ResolutionRef),
    #[serde(rename = "media.resolve.download")]
    MediaResolveDownload(crate::CreateResolvedDownloadRequest),
    #[serde(rename = "media.task.status")]
    MediaTaskStatus(crate::MediaTaskRef),
    #[serde(rename = "media.task.reveal")]
    MediaTaskReveal(crate::MediaTaskRef),
    #[serde(rename = "hello")]
    Hello(HelloPayload),
    #[serde(rename = "ping")]
    Ping(EmptyObject),
    #[serde(rename = "intercept.download")]
    InterceptDownload(CapturePayload),
    #[serde(rename = "intercept.commit")]
    InterceptCommit(HandoffPayload),
    #[serde(rename = "intercept.abort")]
    InterceptAbort(HandoffPayload),
    #[serde(rename = "intercept.status")]
    InterceptStatus(HandoffPayload),
    #[serde(rename = "media.probe")]
    MediaProbe(BrowserProbeRequest),
    #[serde(rename = "media.download")]
    MediaDownload(BrowserMediaRequest),
    #[serde(rename = "download.create")]
    DownloadCreate(BrowserCreateRequest),
    #[serde(rename = "ui.open")]
    UiOpen(BrowserOpenUiRequest),
    #[serde(rename = "rules.ack")]
    RulesAck(RulesAckPayload),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeRequest {
    pub id: String,
    pub version: u32,
    #[serde(flatten)]
    pub body: NativeRequestBody,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum NativeResponseBody {
    #[serde(rename = "draft.retried.result")]
    DraftRetried(EmptyObject),
    #[serde(rename = "media.resolve.start.result")]
    MediaResolveStartResult(crate::MediaResolution),
    #[serde(rename = "media.resolve.status.result")]
    MediaResolveStatusResult(crate::MediaResolution),
    #[serde(rename = "media.resolve.cancel.result")]
    MediaResolveCancelResult(crate::MediaResolution),
    #[serde(rename = "media.resolve.download.result")]
    MediaResolveDownloadResult(crate::BrowserMediaResult),
    #[serde(rename = "media.task.status.result")]
    MediaTaskStatusResult(crate::TaskRow),
    #[serde(rename = "media.task.reveal.result")]
    MediaTaskRevealResult(crate::ActionResponse),
    #[serde(rename = "hello.result")]
    HelloResult(WelcomePayload),
    #[serde(rename = "ping.result")]
    PingResult(WelcomePayload),
    #[serde(rename = "intercept.download.result")]
    InterceptDownloadResult(DecisionPayload),
    #[serde(rename = "intercept.commit.result")]
    InterceptCommitResult(HandoffStatePayload),
    #[serde(rename = "intercept.abort.result")]
    InterceptAbortResult(HandoffStatePayload),
    #[serde(rename = "intercept.status.result")]
    InterceptStatusResult(HandoffStatePayload),
    #[serde(rename = "media.probe.result")]
    MediaProbeResult(ProbeInfo),
    #[serde(rename = "media.download.result")]
    MediaDownloadResult(BrowserMediaResult),
    #[serde(rename = "download.create.result")]
    DownloadCreateResult(BrowserCreateResult),
    #[serde(rename = "ui.open.result")]
    UiOpenResult(BrowserOpenUiResult),
    #[serde(rename = "rules.ack.result")]
    RulesAckResult(EmptyObject),
    #[serde(rename = "error")]
    Error(WireError),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeResponse {
    pub id: String,
    pub version: u32,
    #[serde(flatten)]
    pub body: NativeResponseBody,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEvent {
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub version: u32,
    pub payload: RulesSyncPayload,
}

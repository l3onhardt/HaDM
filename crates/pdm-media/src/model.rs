//! Unified integer-timescale streaming media model shared across HLS and MPEG-DASH.

use std::fmt;
use std::sync::Arc;

use http::HeaderMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

/// Maximum inline `manifest_body` size accepted from browser extension passive peek (`384 KiB`).
pub const MAX_INLINE_MANIFEST_BYTES: usize = 393_216;
/// Maximum remote manifest size fetched over HTTP (`2 MiB`).
pub const MAX_REMOTE_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
/// Maximum number of tracks/variants extracted from a single manifest.
pub const MAX_MANIFEST_TRACKS: usize = 256;
/// Hard safety cap on expanded segment count per track to prevent DoS via malicious manifests.
pub const MAX_TRACK_SEGMENTS: usize = 100_000;

/// Exact rational timestamp/duration represented in integer timescale ticks.
///
/// Avoids floating-point accumulation drift on long VOD presentations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RationalTime {
    pub ticks: u64,
    pub timescale: u64,
}

impl RationalTime {
    pub const ZERO: Self = Self {
        ticks: 0,
        timescale: 1_000_000,
    };

    /// Creates a new `RationalTime`, clamping a zero timescale to `1`.
    pub const fn new(ticks: u64, timescale: u64) -> Self {
        Self {
            ticks,
            timescale: if timescale == 0 { 1 } else { timescale },
        }
    }

    pub const fn from_millis(ms: u64) -> Self {
        Self {
            ticks: ms,
            timescale: 1_000,
        }
    }

    pub const fn from_micros(us: u64) -> Self {
        Self {
            ticks: us,
            timescale: 1_000_000,
        }
    }

    pub const fn from_secs(secs: u64) -> Self {
        Self {
            ticks: secs,
            timescale: 1,
        }
    }

    /// Converts to whole milliseconds using exact `u128` integer division.
    pub const fn to_millis(self) -> u64 {
        let scale = if self.timescale == 0 {
            1
        } else {
            self.timescale
        };
        ((self.ticks as u128).saturating_mul(1_000) / (scale as u128)) as u64
    }

    /// Converts to whole microseconds using exact `u128` integer division.
    pub const fn to_micros(self) -> u64 {
        let scale = if self.timescale == 0 {
            1
        } else {
            self.timescale
        };
        ((self.ticks as u128).saturating_mul(1_000_000) / (scale as u128)) as u64
    }

    /// Rescales to a target timescale (floor division).
    pub const fn rescale(self, target_timescale: u64) -> Self {
        let target = if target_timescale == 0 {
            1
        } else {
            target_timescale
        };
        let src = if self.timescale == 0 {
            1
        } else {
            self.timescale
        };
        if src == target {
            return self;
        }
        let ticks = ((self.ticks as u128).saturating_mul(target as u128) / (src as u128)) as u64;
        Self {
            ticks,
            timescale: target,
        }
    }

    /// Adds two rational times without floating-point arithmetic.
    ///
    /// Preserves the exact timescale if both operands share the same timescale; otherwise
    /// normalizes to microsecond precision (`1_000_000`).
    pub const fn saturating_add(self, rhs: Self) -> Self {
        if self.timescale == rhs.timescale {
            Self {
                ticks: self.ticks.saturating_add(rhs.ticks),
                timescale: self.timescale,
            }
        } else {
            Self {
                ticks: self.to_micros().saturating_add(rhs.to_micros()),
                timescale: 1_000_000,
            }
        }
    }

    /// Parses a non-negative decimal seconds string (e.g. `"6.006"`, `"10"`, `"0.5"`)
    /// purely in integer arithmetic at microsecond (`1_000_000`) timescale.
    pub fn parse_decimal_seconds(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            return None;
        }
        let trimmed = trimmed.strip_prefix('+').unwrap_or(trimmed);
        let (int_part, frac_part) = match trimmed.split_once('.') {
            Some((a, b)) => (a, b),
            None => (trimmed, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        let secs: u64 = if int_part.is_empty() {
            0
        } else {
            int_part.parse().ok()?
        };
        let mut micros: u64 = 0;
        let mut factor: u64 = 100_000;
        for b in frac_part.bytes() {
            if !b.is_ascii_digit() {
                return None;
            }
            if factor > 0 {
                micros += u64::from(b - b'0') * factor;
                factor /= 10;
            }
        }
        let ticks = secs.checked_mul(1_000_000)?.checked_add(micros)?;
        Some(Self::from_micros(ticks))
    }

    /// Parses an ISO 8601 duration (e.g. `"PT1H2M3.5S"`, `"PT30S"`, `"P0DT0H0M12.345S"`)
    /// purely in integer arithmetic at microsecond (`1_000_000`) timescale.
    pub fn parse_iso8601_duration(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let rest = s.strip_prefix('P')?;
        let mut total_micros: u64 = 0;
        let mut in_time = false;
        let mut num_start = 0usize;
        let bytes = rest.as_bytes();
        let mut i = 0usize;

        while i < bytes.len() {
            let b = bytes[i];
            if b == b'T' {
                in_time = true;
                i += 1;
                num_start = i;
                continue;
            }
            if b.is_ascii_digit() || b == b'.' {
                i += 1;
                continue;
            }
            let val_str = &rest[num_start..i];
            if val_str.is_empty() {
                return None;
            }
            let part = Self::parse_decimal_seconds(val_str)?;
            let mult: u64 = match (in_time, b) {
                (false, b'Y') => 365 * 86_400,
                (false, b'M') => 30 * 86_400,
                (false, b'W') => 7 * 86_400,
                (false, b'D') => 86_400,
                (true, b'H') => 3_600,
                (true, b'M') => 60,
                (true, b'S') => 1,
                _ => return None,
            };
            let part_micros = part.ticks.checked_mul(mult)?;
            total_micros = total_micros.checked_add(part_micros)?;
            i += 1;
            num_start = i;
        }

        if num_start != bytes.len() {
            return None;
        }
        Some(Self::from_micros(total_micros))
    }
}

/// Parses frame rates like `"30"`, `"29.97"`, `"30000/1001"`, `"60/1"` into `fps * 1000`
/// using integer arithmetic.
pub fn parse_fps_milli(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((num_s, den_s)) = trimmed.split_once('/') {
        let num: u64 = num_s.trim().parse().ok()?;
        let den: u64 = den_s.trim().parse().ok()?;
        if den == 0 || num == 0 {
            return None;
        }
        let milli = (u128::from(num) * 1_000 + u128::from(den) / 2) / u128::from(den);
        return u32::try_from(milli).ok();
    }
    let rt = RationalTime::parse_decimal_seconds(trimmed)?;
    let milli = (rt.ticks + 500) / 1_000;
    if milli == 0 {
        None
    } else {
        u32::try_from(milli).ok()
    }
}

/// Streaming manifest protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaProtocol {
    Hls,
    Dash,
    Progressive,
}

impl MediaProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Dash => "dash",
            Self::Progressive => "progressive",
        }
    }

    pub fn engine_name(self) -> &'static str {
        match self {
            Self::Hls => "media_hls",
            Self::Dash => "media_dash",
            Self::Progressive => "http",
        }
    }
}

/// Logical track role matching `docs/protocol-and-ipc.md` + subtitle support.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackRole {
    Video,
    Audio,
    Subtitle,
    Muxed,
}

impl TrackRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Subtitle => "subtitle",
            Self::Muxed => "muxed",
        }
    }
}

/// Output mux container format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerFormat {
    Original,
    Mp4,
    Mkv,
    Webm,
    M4a,
}

impl ContainerFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Original => "bin",
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::Webm => "webm",
            Self::M4a => "m4a",
        }
    }

    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "original" => Some(Self::Original),
            "mp4" => Some(Self::Mp4),
            "mkv" | "matroska" => Some(Self::Mkv),
            "webm" => Some(Self::Webm),
            "m4a" => Some(Self::M4a),
            _ => None,
        }
    }
}

/// Segment payload wire container format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentContainer {
    MpegTs,
    Fmp4,
    Webm,
    WebVtt,
    Raw,
}

impl SegmentContainer {
    pub fn staging_ext(self) -> &'static str {
        match self {
            Self::MpegTs => "ts",
            Self::Fmp4 => "mp4",
            Self::Webm => "webm",
            Self::WebVtt => "vtt",
            Self::Raw => "bin",
        }
    }
}

/// High-level encryption classification surfaced to UI & IPC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionKind {
    None,
    Aes128,
    Drm,
    Unknown,
}

/// Identified DRM protection scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrmSystem {
    Widevine,
    PlayReady,
    FairPlay,
    Cenc,
    SampleAes,
    Unknown,
}

impl DrmSystem {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Widevine => "widevine",
            Self::PlayReady => "playready",
            Self::FairPlay => "fairplay",
            Self::Cenc => "cenc",
            Self::SampleAes => "sample_aes",
            Self::Unknown => "unknown",
        }
    }

    /// Maps DASH `schemeIdUri` / HLS `KEYFORMAT` UUIDs to a `DrmSystem`.
    pub fn from_scheme_uri(uri: &str) -> Option<Self> {
        let lower = uri.trim().to_ascii_lowercase();
        if lower.contains("edef8ba9-79d6-4ace-a3c8-27dcd51d21ed") || lower.contains("widevine") {
            Some(Self::Widevine)
        } else if lower.contains("9a04f079-9840-4286-ab92-e65be0885f95")
            || lower.contains("playready")
        {
            Some(Self::PlayReady)
        } else if lower.contains("94ce86fb-07ff-4f43-adb8-93d2fa968ca2")
            || lower.contains("com.apple.streamingkeydelivery")
            || lower.contains("fairplay")
        {
            Some(Self::FairPlay)
        } else if lower.contains("mp4protection") || lower.contains("cenc") {
            Some(Self::Cenc)
        } else if lower.starts_with("urn:uuid:") {
            Some(Self::Unknown)
        } else {
            None
        }
    }
}

impl fmt::Display for DrmSystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Half-open byte range `(offset, length)` for `#EXT-X-BYTERANGE` or DASH `mediaRange`/`range`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteRange {
    pub offset: u64,
    pub length: u64,
}

impl ByteRange {
    /// Returns the inclusive end byte offset (`offset + length - 1`), or `None` if `length == 0`.
    pub fn end_inclusive(self) -> Option<u64> {
        if self.length == 0 {
            None
        } else {
            self.offset.checked_add(self.length - 1)
        }
    }

    /// Returns the exclusive end byte offset (`offset + length`).
    pub fn end_exclusive(self) -> u64 {
        self.offset.saturating_add(self.length)
    }

    /// Formats an HTTP `Range` header value (`bytes=start-end`).
    pub fn to_http_range_header(self) -> Option<String> {
        let end = self.end_inclusive()?;
        Some(format!("bytes={}-{end}", self.offset))
    }

    /// Parses an inclusive DASH byte range (`"0-799"` -> `offset = 0, length = 800`).
    pub fn parse_inclusive_dash(raw: &str) -> Option<Self> {
        let (start_s, end_s) = raw.trim().split_once('-')?;
        let start: u64 = start_s.trim().parse().ok()?;
        let end: u64 = end_s.trim().parse().ok()?;
        if end < start {
            return None;
        }
        Some(Self {
            offset: start,
            length: end.checked_sub(start)?.checked_add(1)?,
        })
    }
}

/// Per-segment encryption parameters.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SegmentEncryption {
    None,
    Aes128 {
        key_uri: Url,
        iv: [u8; 16],
        key_format: Option<String>,
    },
    Drm {
        system: DrmSystem,
    },
}

/// Initialization segment (`#EXT-X-MAP` or DASH `<Initialization>`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InitSegment {
    pub uri: Url,
    pub byte_range: Option<ByteRange>,
    pub encryption: SegmentEncryption,
}

mod opt_arc_serde {
    use std::sync::Arc;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T, S>(val: &Option<Arc<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: Serialize,
        S: Serializer,
    {
        match val {
            Some(arc) => serializer.serialize_some(arc.as_ref()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<Arc<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let opt = Option::<T>::deserialize(deserializer)?;
        Ok(opt.map(Arc::new))
    }
}

/// Individual media segment inside a `Track`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentRef {
    pub ordinal: u64,
    pub media_sequence: u64,
    pub discontinuity_epoch: u32,
    pub uri: Url,
    pub byte_range: Option<ByteRange>,
    #[serde(with = "opt_arc_serde")]
    pub init: Option<Arc<InitSegment>>,
    pub start_time: RationalTime,
    pub duration: RationalTime,
    pub encryption: SegmentEncryption,
}

/// Normalized selectable track (video, audio, subtitle, or muxed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub id: String,
    pub role: TrackRole,
    pub label: Option<String>,
    pub codec: Option<String>,
    pub mime_type: Option<String>,
    pub language: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps_milli: Option<u32>,
    pub hdr: bool,
    pub bitrate_bps: Option<u64>,
    pub duration: Option<RationalTime>,
    pub estimated_bytes: Option<u64>,
    pub is_drm: bool,
    pub drm_system: Option<DrmSystem>,
    pub encryption: EncryptionKind,
    pub segment_container: SegmentContainer,
    pub playlist_uri: Option<Url>,
    pub segments: Vec<SegmentRef>,
    pub segment_count: Option<u64>,
    pub audio_group_id: Option<String>,
    pub subtitle_group_id: Option<String>,
    pub group_id: Option<String>,
    pub is_default: bool,
}

impl Track {
    /// Computes bitrate-derived byte estimate `bitrate_bps * duration_ms / 8000`.
    pub fn compute_estimated_bytes(&self) -> Option<u64> {
        let bps = self.bitrate_bps?;
        let dur_ms = self.duration?.to_millis();
        if dur_ms == 0 {
            return None;
        }
        let bytes = (u128::from(bps).saturating_mul(u128::from(dur_ms))) / 8_000;
        u64::try_from(bytes).ok()
    }

    /// Synthesizes a clean human-readable label if none was provided by the manifest.
    pub fn display_label(&self) -> String {
        if let Some(ref lbl) = self.label
            && !lbl.trim().is_empty()
        {
            return lbl.clone();
        }
        match self.role {
            TrackRole::Video | TrackRole::Muxed => {
                let mut parts = Vec::new();
                if let Some(h) = self.height {
                    if h >= 2160 {
                        parts.push("4K".to_string());
                    } else {
                        parts.push(format!("{h}p"));
                    }
                } else if let Some(bps) = self.bitrate_bps {
                    parts.push(format!("{} kbps", bps / 1000));
                } else {
                    parts.push(self.id.clone());
                }
                if let Some(fps) = self.fps_milli
                    && fps > 31_000
                {
                    parts.push(format!("{}fps", (fps + 500) / 1000));
                }
                if self.hdr {
                    parts.push("HDR".to_string());
                }
                parts.join(" ")
            }
            TrackRole::Audio => {
                let mut parts = Vec::new();
                if let Some(ref lang) = self.language {
                    parts.push(lang.clone());
                } else {
                    parts.push("Audio".to_string());
                }
                if let Some(bps) = self.bitrate_bps {
                    parts.push(format!("{} kbps", bps / 1000));
                }
                parts.join(" ")
            }
            TrackRole::Subtitle => self
                .language
                .clone()
                .unwrap_or_else(|| format!("Subtitle {}", self.id)),
        }
    }
}

/// Pre-paired primary + compatible audio/subtitle variant option for UI & selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variant {
    pub id: String,
    pub primary_id: String,
    pub audio_ids: Vec<String>,
    pub subtitle_ids: Vec<String>,
    pub containers: Vec<ContainerFormat>,
    pub estimated_bytes: Option<u64>,
}

/// Single presentation period (1 period for HLS; 1+ periods for multi-period DASH).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Period {
    pub id: Option<String>,
    pub start: RationalTime,
    pub duration: Option<RationalTime>,
    pub tracks: Vec<Track>,
}

/// Unified parsed media presentation (`MediaProbe`) returned by HLS and DASH parsers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaProbe {
    pub protocol: MediaProtocol,
    pub base_url: Url,
    pub is_live: bool,
    pub duration: Option<RationalTime>,
    pub duration_ms: Option<u64>,
    pub fingerprint: String,
    pub is_drm: bool,
    pub drm_systems: Vec<DrmSystem>,
    pub periods: Vec<Period>,
    pub tracks: Vec<Track>,
    pub variants: Vec<Variant>,
}

impl MediaProbe {
    /// Looks up a track by its `id`.
    pub fn track(&self, id: &str) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }

    /// Returns a mutable reference to a track by `id`.
    pub fn track_mut(&mut self, id: &str) -> Option<&mut Track> {
        self.tracks.iter_mut().find(|t| t.id == id)
    }

    /// Computes a deterministic 64-char hex SHA-256 fingerprint over the normalized tracks.
    pub fn compute_fingerprint(
        protocol: MediaProtocol,
        is_live: bool,
        duration_ms: Option<u64>,
        tracks: &[Track],
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(protocol.as_str().as_bytes());
        hasher.update([u8::from(is_live)]);
        if let Some(ms) = duration_ms {
            hasher.update(ms.to_le_bytes());
        }
        for t in tracks {
            hasher.update(t.id.as_bytes());
            hasher.update([0]);
            hasher.update(t.role.as_str().as_bytes());
            hasher.update([0]);
            if let Some(ref c) = t.codec {
                hasher.update(c.as_bytes());
            }
            hasher.update([0]);
            if let Some(w) = t.width {
                hasher.update(w.to_le_bytes());
            }
            if let Some(h) = t.height {
                hasher.update(h.to_le_bytes());
            }
            if let Some(bps) = t.bitrate_bps {
                hasher.update(bps.to_le_bytes());
            }
            hasher.update([u8::from(t.hdr), u8::from(t.is_drm)]);
            if let Some(sc) = t.segment_count {
                hasher.update(sc.to_le_bytes());
            }
        }
        hex::encode(hasher.finalize())
    }
}

/// Input to manifest probing supporting inline browser-captured `manifest_body`
/// (zero redundant HTTP fetch) or remote fetch via `HttpTransport`.
#[derive(Clone, Debug)]
pub struct ManifestInput {
    pub url: Url,
    pub headers: HeaderMap,
    pub manifest_body: Option<String>,
}

impl ManifestInput {
    pub fn remote(url: Url) -> Self {
        Self {
            url,
            headers: HeaderMap::new(),
            manifest_body: None,
        }
    }

    pub fn inline(url: Url, manifest_body: impl Into<String>) -> Self {
        Self {
            url,
            headers: HeaderMap::new(),
            manifest_body: Some(manifest_body.into()),
        }
    }

    pub fn with_headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }
}

/// Determines compatible lossless output containers for a primary + optional audio codec pair.
pub fn compatible_containers(
    primary_codec: Option<&str>,
    audio_codec: Option<&str>,
    primary_container: SegmentContainer,
    audio_container: Option<SegmentContainer>,
) -> Vec<ContainerFormat> {
    let mp4_friendly_video = |c: &str| {
        let l = c.to_ascii_lowercase();
        l.starts_with("avc")
            || l.starts_with("hvc")
            || l.starts_with("hev")
            || l.starts_with("av01")
            || l.starts_with("dvh")
            || l.starts_with("dva")
            || l.starts_with("mp4v")
    };
    let mp4_friendly_audio = |c: &str| {
        let l = c.to_ascii_lowercase();
        l.starts_with("mp4a")
            || l.starts_with("ac-3")
            || l.starts_with("ec-3")
            || l.starts_with("alac")
            || l.starts_with("flac")
            || l.starts_with("opus")
    };
    let webm_friendly_video = |c: &str| {
        let l = c.to_ascii_lowercase();
        l.starts_with("vp8") || l.starts_with("vp9") || l.starts_with("vp09") || l.starts_with("av01")
    };
    let webm_friendly_audio = |c: &str| {
        let l = c.to_ascii_lowercase();
        l.starts_with("opus") || l.starts_with("vorbis")
    };

    let p_is_webm = primary_container == SegmentContainer::Webm
        || primary_codec.is_some_and(webm_friendly_video);
    let a_is_webm = audio_container == Some(SegmentContainer::Webm)
        || audio_codec.is_some_and(webm_friendly_audio);
    let p_is_mp4 = primary_codec.map_or(primary_container != SegmentContainer::Webm, |c| {
        c.split(',').any(|part| mp4_friendly_video(part.trim()) || mp4_friendly_audio(part.trim()))
    });
    let a_is_mp4 = audio_codec.map_or(
        audio_container != Some(SegmentContainer::Webm),
        mp4_friendly_audio,
    );

    let mut out = Vec::new();
    if p_is_mp4 && a_is_mp4 && !p_is_webm {
        out.push(ContainerFormat::Mp4);
        out.push(ContainerFormat::Mkv);
    } else if p_is_webm && (audio_codec.is_none() || a_is_webm) {
        out.push(ContainerFormat::Mkv);
        out.push(ContainerFormat::Webm);
    } else {
        out.push(ContainerFormat::Mkv);
        out.push(ContainerFormat::Mp4);
    }
    out
}

/// Checks whether a codec string indicates HDR (Dolby Vision / HDR10 Main 10 profile).
pub fn codec_indicates_hdr(codec: &str) -> bool {
    for part in codec.split(',') {
        let c = part.trim().to_ascii_lowercase();
        if c.starts_with("dvh1") || c.starts_with("dvhe") || c.starts_with("dvav") || c.starts_with("dva1") {
            return true;
        }
        // VP9 profile 2 (10-bit HDR): vp09.02...
        if c.starts_with("vp09.02.") {
            return true;
        }
    }
    false
}

/// Builds pre-paired `Variant`s from a normalized track list.
pub fn build_variants(tracks: &[Track]) -> Vec<Variant> {
    let audio_tracks: Vec<&Track> = tracks
        .iter()
        .filter(|t| t.role == TrackRole::Audio)
        .collect();
    let subtitle_tracks: Vec<&Track> = tracks
        .iter()
        .filter(|t| t.role == TrackRole::Subtitle)
        .collect();

    let mut variants = Vec::new();
    let mut primary_tracks: Vec<&Track> = tracks
        .iter()
        .filter(|t| matches!(t.role, TrackRole::Video | TrackRole::Muxed))
        .collect();

    // Audio-only manifests still expose audio tracks as primary variants.
    if primary_tracks.is_empty() {
        primary_tracks = audio_tracks.clone();
    }

    for (idx, primary) in primary_tracks.iter().enumerate() {
        let paired_audio: Vec<&Track> = if primary.role == TrackRole::Video {
            if let Some(ref gid) = primary.audio_group_id {
                let matched: Vec<&Track> = audio_tracks
                    .iter()
                    .copied()
                    .filter(|a| a.group_id.as_deref() == Some(gid.as_str()))
                    .collect();
                if matched.is_empty() {
                    audio_tracks.clone()
                } else {
                    matched
                }
            } else {
                audio_tracks.clone()
            }
        } else {
            Vec::new()
        };

        let paired_subs: Vec<String> = if let Some(ref gid) = primary.subtitle_group_id {
            subtitle_tracks
                .iter()
                .filter(|s| s.group_id.as_deref() == Some(gid.as_str()))
                .map(|s| s.id.clone())
                .collect()
        } else {
            subtitle_tracks.iter().map(|s| s.id.clone()).collect()
        };

        let default_audio = paired_audio
            .iter()
            .copied()
            .find(|a| a.is_default)
            .or_else(|| paired_audio.first().copied());

        let containers = if primary.role == TrackRole::Audio {
            if primary
                .codec
                .as_deref()
                .is_some_and(|c| c.to_ascii_lowercase().starts_with("mp4a"))
            {
                vec![ContainerFormat::M4a, ContainerFormat::Mkv]
            } else {
                vec![ContainerFormat::Mkv, ContainerFormat::M4a]
            }
        } else {
            compatible_containers(
                primary.codec.as_deref(),
                default_audio.and_then(|a| a.codec.as_deref()),
                primary.segment_container,
                default_audio.map(|a| a.segment_container),
            )
        };

        let estimated_bytes = match (
            primary.estimated_bytes,
            default_audio.and_then(|a| a.estimated_bytes),
        ) {
            (Some(p), Some(a)) => Some(p.saturating_add(a)),
            (Some(p), None) => Some(p),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        };

        variants.push(Variant {
            id: format!("v{}", idx + 1),
            primary_id: primary.id.clone(),
            audio_ids: paired_audio.iter().map(|a| a.id.clone()).collect(),
            subtitle_ids: paired_subs,
            containers,
            estimated_bytes,
        });
    }

    variants
}

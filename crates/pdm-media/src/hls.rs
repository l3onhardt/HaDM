//! Pure-Rust RFC 8216 HLS (`.m3u8`) master & media playlist parser.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pdm_core::Fault;
use url::Url;

use crate::crypto::{derive_hls_sequence_iv, parse_hls_iv};
use crate::model::{
    ByteRange, DrmSystem, EncryptionKind, InitSegment, MAX_MANIFEST_TRACKS,
    MAX_REMOTE_MANIFEST_BYTES, MAX_TRACK_SEGMENTS, MediaProbe, MediaProtocol, Period, RationalTime,
    SegmentContainer, SegmentEncryption, SegmentRef, Track, TrackRole, build_variants,
    codec_indicates_hdr, parse_fps_milli,
};

/// Parsed HLS media playlist (single variant or rendition).
#[derive(Clone, Debug)]
pub struct HlsMediaPlaylist {
    pub base_url: Url,
    pub target_duration_secs: Option<u64>,
    pub media_sequence: u64,
    pub discontinuity_sequence: u32,
    pub is_live: bool,
    pub duration: RationalTime,
    pub encryption: EncryptionKind,
    pub is_drm: bool,
    pub drm_system: Option<DrmSystem>,
    pub segment_container: SegmentContainer,
    pub segments: Vec<SegmentRef>,
}

/// Active `#EXT-X-KEY` state while walking a media playlist.
#[derive(Clone, Debug)]
enum ActiveKey {
    None,
    Aes128 {
        key_uri: Url,
        explicit_iv: Option<[u8; 16]>,
        key_format: Option<String>,
    },
    Drm {
        system: DrmSystem,
    },
}

/// Parses an HLS master or media playlist into a unified `MediaProbe`.
pub fn parse_hls_manifest(body: &str, base_url: &Url) -> Result<MediaProbe, Fault> {
    if body.len() > MAX_REMOTE_MANIFEST_BYTES {
        return Err(Fault::new(
            "PAYLOAD_TOO_LARGE",
            "HLS manifest exceeds 2 MiB safety limit",
            false,
        ));
    }

    let cleaned = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut lines = cleaned.lines().map(str::trim).peekable();

    let first_non_empty = lines.find(|l| !l.is_empty()).ok_or_else(|| {
        Fault::new("INVALID_MANIFEST", "Empty HLS manifest", false)
    })?;
    if !first_non_empty.starts_with("#EXTM3U") {
        return Err(Fault::new(
            "INVALID_MANIFEST",
            "HLS manifest missing required #EXTM3U header",
            false,
        ));
    }

    let is_master = cleaned.lines().any(|raw| {
        let l = raw.trim();
        l.starts_with("#EXT-X-STREAM-INF:") || l.starts_with("#EXT-X-I-FRAME-STREAM-INF:")
    });

    if is_master {
        parse_master_playlist(cleaned, base_url)
    } else {
        let media = parse_media_playlist(cleaned, base_url)?;
        let duration_ms = Some(media.duration.to_millis());
        let segment_count = Some(media.segments.len() as u64);
        let role = infer_media_playlist_role(&media);
        let track = Track {
            id: "main".to_string(),
            role,
            label: Some("Main Stream".to_string()),
            codec: None,
            mime_type: None,
            language: None,
            width: None,
            height: None,
            fps_milli: None,
            hdr: false,
            bitrate_bps: None,
            duration: Some(media.duration),
            estimated_bytes: None,
            is_drm: media.is_drm,
            drm_system: media.drm_system,
            encryption: media.encryption,
            segment_container: media.segment_container,
            playlist_uri: Some(base_url.clone()),
            segments: media.segments,
            segment_count,
            audio_group_id: None,
            subtitle_group_id: None,
            group_id: None,
            is_default: true,
        };

        let tracks = vec![track];
        let variants = build_variants(&tracks);
        let drm_systems: Vec<DrmSystem> = media.drm_system.into_iter().collect();
        let fingerprint =
            MediaProbe::compute_fingerprint(MediaProtocol::Hls, media.is_live, duration_ms, &tracks);
        let periods = vec![Period {
            id: Some("0".to_string()),
            start: RationalTime::ZERO,
            duration: Some(media.duration),
            tracks: tracks.clone(),
        }];

        Ok(MediaProbe {
            protocol: MediaProtocol::Hls,
            base_url: base_url.clone(),
            is_live: media.is_live,
            duration: Some(media.duration),
            duration_ms,
            fingerprint,
            is_drm: media.is_drm,
            drm_systems,
            periods,
            tracks,
            variants,
        })
    }
}

/// Parses an HLS media playlist (`#EXTINF`, `#EXT-X-MAP`, `#EXT-X-BYTERANGE`, `#EXT-X-KEY`, etc.).
pub fn parse_media_playlist(body: &str, base_url: &Url) -> Result<HlsMediaPlaylist, Fault> {
    if body.len() > MAX_REMOTE_MANIFEST_BYTES {
        return Err(Fault::new(
            "PAYLOAD_TOO_LARGE",
            "HLS media playlist exceeds 2 MiB safety limit",
            false,
        ));
    }

    let cleaned = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut lines = cleaned.lines().map(str::trim);
    let first = lines.find(|l| !l.is_empty()).ok_or_else(|| {
        Fault::new("INVALID_MANIFEST", "Empty HLS media playlist", false)
    })?;
    if !first.starts_with("#EXTM3U") {
        return Err(Fault::new(
            "INVALID_MANIFEST",
            "HLS media playlist missing #EXTM3U header",
            false,
        ));
    }

    let mut target_duration_secs: Option<u64> = None;
    let mut media_sequence: u64 = 0;
    let mut next_seq: u64 = 0;
    let mut seq_set = false;
    let mut discontinuity_sequence: u32 = 0;
    let mut discontinuity_epoch: u32 = 0;
    let mut has_endlist = false;
    let mut is_vod_type = false;

    let mut active_key = ActiveKey::None;
    let mut current_init: Option<Arc<InitSegment>> = None;
    let mut init_cache: HashMap<InitSegment, Arc<InitSegment>> = HashMap::new();

    let mut pending_duration: Option<RationalTime> = None;
    let mut pending_byterange: Option<ByteRange> = None;
    let mut last_byterange_end: Option<u64> = None;

    let mut current_time = RationalTime::ZERO;
    let mut segments: Vec<SegmentRef> = Vec::new();

    let mut seen_aes128 = false;
    let mut seen_drm: Option<DrmSystem> = None;
    let mut detected_container: Option<SegmentContainer> = None;

    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line == "#EXTM3U" {
            continue;
        }

        if let Some(val) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target_duration_secs = val.trim().parse::<u64>().ok();
        } else if let Some(val) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(seq) = val.trim().parse::<u64>() {
                media_sequence = seq;
                if !seq_set {
                    next_seq = seq;
                    seq_set = true;
                }
            }
        } else if let Some(val) = line.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:") {
            if let Ok(dseq) = val.trim().parse::<u32>() {
                discontinuity_sequence = dseq;
                discontinuity_epoch = dseq;
            }
        } else if let Some(val) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
            if val.trim().eq_ignore_ascii_case("VOD") {
                is_vod_type = true;
            }
        } else if line == "#EXT-X-ENDLIST" {
            has_endlist = true;
        } else if line == "#EXT-X-DISCONTINUITY" {
            discontinuity_epoch = discontinuity_epoch.saturating_add(1);
            last_byterange_end = None;
        } else if let Some(attr_str) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_attribute_list(attr_str);
            active_key = parse_ext_x_key(&attrs, base_url)?;
            match &active_key {
                ActiveKey::Aes128 { .. } => seen_aes128 = true,
                ActiveKey::Drm { system } => {
                    if seen_drm.is_none() {
                        seen_drm = Some(*system);
                    }
                }
                ActiveKey::None => {}
            }
        } else if let Some(attr_str) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_attribute_list(attr_str);
            let uri_raw = attrs.get("URI").ok_or_else(|| {
                Fault::new("INVALID_MANIFEST", "#EXT-X-MAP missing required URI", false)
            })?;
            let map_uri = resolve_url(base_url, uri_raw)?;
            let map_range = match attrs.get("BYTERANGE") {
                Some(br) => Some(parse_hls_byterange(br, None)?),
                None => None,
            };
            let map_enc = active_key_to_segment_encryption(&active_key, next_seq);
            let init_key = InitSegment {
                uri: map_uri,
                byte_range: map_range,
                encryption: map_enc,
            };
            let arc_init = init_cache
                .entry(init_key.clone())
                .or_insert_with(|| Arc::new(init_key))
                .clone();
            current_init = Some(arc_init);
            detected_container = Some(SegmentContainer::Fmp4);
        } else if let Some(val) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let br = parse_hls_byterange(val.trim(), last_byterange_end)?;
            last_byterange_end = Some(br.end_exclusive());
            pending_byterange = Some(br);
        } else if let Some(val) = line.strip_prefix("#EXTINF:") {
            let dur_str = val.split(',').next().unwrap_or("").trim();
            let dur = RationalTime::parse_decimal_seconds(dur_str).ok_or_else(|| {
                Fault::new(
                    "INVALID_MANIFEST",
                    format!("Invalid #EXTINF duration: {dur_str}"),
                    false,
                )
            })?;
            pending_duration = Some(dur);
        } else if line.starts_with('#') {
            // Other comments / non-segment tags
            continue;
        } else {
            // Segment URI line
            if segments.len() >= MAX_TRACK_SEGMENTS {
                return Err(Fault::new(
                    "INVALID_MANIFEST",
                    "HLS media playlist exceeds maximum segment limit",
                    false,
                ));
            }
            let seg_uri = resolve_url(base_url, line)?;
            let duration = pending_duration.take().unwrap_or(RationalTime::ZERO);
            let byte_range = pending_byterange.take();
            if byte_range.is_none() {
                last_byterange_end = None;
            }

            if detected_container.is_none() {
                detected_container = Some(infer_container_from_uri(&seg_uri));
            }

            let seq = next_seq;
            next_seq = next_seq.saturating_add(1);
            let encryption = active_key_to_segment_encryption(&active_key, seq);

            let ordinal = segments.len() as u64;
            segments.push(SegmentRef {
                ordinal,
                media_sequence: seq,
                discontinuity_epoch,
                uri: seg_uri,
                byte_range,
                init: current_init.clone(),
                start_time: current_time,
                duration,
                encryption,
            });
            current_time = current_time.saturating_add(duration);
        }
    }

    let is_live = !(has_endlist || is_vod_type);
    let (is_drm, encryption, drm_system) = if let Some(sys) = seen_drm {
        (true, EncryptionKind::Drm, Some(sys))
    } else if seen_aes128 {
        (false, EncryptionKind::Aes128, None)
    } else {
        (false, EncryptionKind::None, None)
    };

    Ok(HlsMediaPlaylist {
        base_url: base_url.clone(),
        target_duration_secs,
        media_sequence,
        discontinuity_sequence,
        is_live,
        duration: current_time,
        encryption,
        is_drm,
        drm_system,
        segment_container: detected_container.unwrap_or(SegmentContainer::MpegTs),
        segments,
    })
}

fn parse_master_playlist(body: &str, base_url: &Url) -> Result<MediaProbe, Fault> {
    let mut audio_tracks: Vec<Track> = Vec::new();
    let mut subtitle_tracks: Vec<Track> = Vec::new();
    let mut video_tracks: Vec<Track> = Vec::new();
    let mut audio_groups_with_uri: HashSet<String> = HashSet::new();

    let mut session_drm: Vec<DrmSystem> = Vec::new();
    let mut session_aes128 = false;

    let mut pending_stream_inf: Option<HashMap<String, String>> = None;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line == "#EXTM3U" {
            continue;
        }

        if let Some(attr_str) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            let attrs = parse_attribute_list(attr_str);
            match parse_ext_x_key(&attrs, base_url)? {
                ActiveKey::Drm { system } => {
                    if !session_drm.contains(&system) {
                        session_drm.push(system);
                    }
                }
                ActiveKey::Aes128 { .. } => session_aes128 = true,
                ActiveKey::None => {}
            }
        } else if let Some(attr_str) = line.strip_prefix("#EXT-X-MEDIA:") {
            let attrs = parse_attribute_list(attr_str);
            let media_type = attrs
                .get("TYPE")
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_default();
            let group_id = attrs.get("GROUP-ID").cloned();
            let name = attrs.get("NAME").cloned();
            let language = attrs.get("LANGUAGE").cloned();
            let is_default = attrs
                .get("DEFAULT")
                .is_some_and(|v| v.eq_ignore_ascii_case("YES"));
            let uri = match attrs.get("URI") {
                Some(u) if !u.trim().is_empty() => Some(resolve_url(base_url, u)?),
                _ => None,
            };

            match media_type.as_str() {
                "AUDIO" => {
                    if let (Some(gid), Some(_)) = (&group_id, &uri) {
                        audio_groups_with_uri.insert(gid.clone());
                    }
                    if let Some(playlist_uri) = uri {
                        let idx = audio_tracks.len() + 1;
                        let id = format!("a{idx}");
                        let container = infer_container_from_uri(&playlist_uri);
                        audio_tracks.push(Track {
                            id,
                            role: TrackRole::Audio,
                            label: name,
                            codec: None,
                            mime_type: None,
                            language,
                            width: None,
                            height: None,
                            fps_milli: None,
                            hdr: false,
                            bitrate_bps: None,
                            duration: None,
                            estimated_bytes: None,
                            is_drm: !session_drm.is_empty(),
                            drm_system: session_drm.first().copied(),
                            encryption: if !session_drm.is_empty() {
                                EncryptionKind::Drm
                            } else if session_aes128 {
                                EncryptionKind::Aes128
                            } else {
                                EncryptionKind::None
                            },
                            segment_container: container,
                            playlist_uri: Some(playlist_uri),
                            segments: Vec::new(),
                            segment_count: None,
                            audio_group_id: None,
                            subtitle_group_id: None,
                            group_id,
                            is_default,
                        });
                    }
                }
                "SUBTITLES" => {
                    if let Some(playlist_uri) = uri {
                        let idx = subtitle_tracks.len() + 1;
                        let id = format!("s{idx}");
                        subtitle_tracks.push(Track {
                            id,
                            role: TrackRole::Subtitle,
                            label: name,
                            codec: Some("wvtt".to_string()),
                            mime_type: Some("text/vtt".to_string()),
                            language,
                            width: None,
                            height: None,
                            fps_milli: None,
                            hdr: false,
                            bitrate_bps: None,
                            duration: None,
                            estimated_bytes: None,
                            is_drm: false,
                            drm_system: None,
                            encryption: EncryptionKind::None,
                            segment_container: SegmentContainer::WebVtt,
                            playlist_uri: Some(playlist_uri),
                            segments: Vec::new(),
                            segment_count: None,
                            audio_group_id: None,
                            subtitle_group_id: None,
                            group_id,
                            is_default,
                        });
                    }
                }
                _ => {}
            }
        } else if let Some(attr_str) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_stream_inf = Some(parse_attribute_list(attr_str));
        } else if line.starts_with('#') {
            continue;
        } else if let Some(attrs) = pending_stream_inf.take() {
            if video_tracks.len() + audio_tracks.len() + subtitle_tracks.len()
                >= MAX_MANIFEST_TRACKS
            {
                continue;
            }
            let playlist_uri = resolve_url(base_url, line)?;
            let bandwidth = attrs
                .get("AVERAGE-BANDWIDTH")
                .or_else(|| attrs.get("BANDWIDTH"))
                .and_then(|v| v.parse::<u64>().ok());
            let (width, height) = attrs
                .get("RESOLUTION")
                .and_then(|r| parse_resolution(r))
                .map_or((None, None), |(w, h)| (Some(w), Some(h)));
            let fps_milli = attrs.get("FRAME-RATE").and_then(|f| parse_fps_milli(f));
            let codecs = attrs.get("CODECS").cloned();
            let video_range = attrs
                .get("VIDEO-RANGE")
                .map(|s| s.trim().to_ascii_uppercase());
            let hdr = matches!(video_range.as_deref(), Some("PQ") | Some("HLG"))
                || codecs.as_deref().is_some_and(codec_indicates_hdr);
            let audio_group_id = attrs.get("AUDIO").cloned();
            let subtitle_group_id = attrs.get("SUBTITLES").cloned();
            let explicit_name = attrs.get("NAME").cloned();

            let is_audio_only = width.is_none()
                && height.is_none()
                && codecs.as_deref().is_some_and(is_audio_only_codecs);

            let has_separate_audio = audio_group_id
                .as_ref()
                .is_some_and(|gid| audio_groups_with_uri.contains(gid));

            let role = if is_audio_only {
                TrackRole::Audio
            } else if has_separate_audio {
                TrackRole::Video
            } else {
                TrackRole::Muxed
            };

            let id = if role == TrackRole::Audio {
                format!("a{}", audio_tracks.len() + 1)
            } else if let Some(h) = height {
                let candidate = format!("v{h}p");
                if video_tracks.iter().any(|t| t.id == candidate) {
                    format!("v{h}p_{}", video_tracks.len() + 1)
                } else {
                    candidate
                }
            } else {
                format!("v{}", video_tracks.len() + 1)
            };

            let mut track = Track {
                id,
                role,
                label: explicit_name,
                codec: codecs,
                mime_type: None,
                language: None,
                width,
                height,
                fps_milli,
                hdr,
                bitrate_bps: bandwidth,
                duration: None,
                estimated_bytes: None,
                is_drm: !session_drm.is_empty(),
                drm_system: session_drm.first().copied(),
                encryption: if !session_drm.is_empty() {
                    EncryptionKind::Drm
                } else if session_aes128 {
                    EncryptionKind::Aes128
                } else {
                    EncryptionKind::None
                },
                segment_container: SegmentContainer::MpegTs,
                playlist_uri: Some(playlist_uri),
                segments: Vec::new(),
                segment_count: None,
                audio_group_id,
                subtitle_group_id,
                group_id: None,
                is_default: video_tracks.is_empty(),
            };
            if track.label.is_none() {
                track.label = Some(track.display_label());
            }

            if role == TrackRole::Audio {
                audio_tracks.push(track);
            } else {
                video_tracks.push(track);
            }
        }
    }

    // Propagate audio codec hint from video CODECS strings if audio track codec is unknown
    for audio in &mut audio_tracks {
        if audio.codec.is_none()
            && let Some(ref gid) = audio.group_id
        {
            for v in &video_tracks {
                if v.audio_group_id.as_deref() == Some(gid.as_str())
                    && let Some(ref c) = v.codec
                    && let Some(ac) = extract_audio_codec(c)
                {
                    audio.codec = Some(ac);
                    break;
                }
            }
        }
    }

    // Sort video tracks highest resolution/bitrate first for clean UI presentation
    video_tracks.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| b.bitrate_bps.unwrap_or(0).cmp(&a.bitrate_bps.unwrap_or(0)))
    });

    let mut tracks = Vec::with_capacity(
        video_tracks.len() + audio_tracks.len() + subtitle_tracks.len(),
    );
    tracks.extend(video_tracks);
    tracks.extend(audio_tracks);
    tracks.extend(subtitle_tracks);

    if tracks.is_empty() {
        return Err(Fault::new(
            "INVALID_MANIFEST",
            "HLS master playlist contained no usable streams",
            false,
        ));
    }

    let variants = build_variants(&tracks);
    let is_drm = !session_drm.is_empty() || tracks.iter().any(|t| t.is_drm);
    let fingerprint = MediaProbe::compute_fingerprint(MediaProtocol::Hls, false, None, &tracks);
    let periods = vec![Period {
        id: Some("0".to_string()),
        start: RationalTime::ZERO,
        duration: None,
        tracks: tracks.clone(),
    }];

    Ok(MediaProbe {
        protocol: MediaProtocol::Hls,
        base_url: base_url.clone(),
        is_live: false,
        duration: None,
        duration_ms: None,
        fingerprint,
        is_drm,
        drm_systems: session_drm,
        periods,
        tracks,
        variants,
    })
}

/// Parses an RFC 8216 attribute list `KEY=VALUE,KEY2="VALUE,WITH,COMMAS"`.
pub fn parse_attribute_list(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        while i < len && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let key_start = i;
        while i < len && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            while i < len && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }
        let key = input[key_start..i].trim().to_ascii_uppercase();
        i += 1; // skip '='

        let val = if i < len && bytes[i] == b'"' {
            i += 1;
            let mut out = String::new();
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 1;
                    out.push(bytes[i] as char);
                    i += 1;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    let ch = input[i..].chars().next().unwrap();
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            while i < len && bytes[i] != b',' {
                i += 1;
            }
            out
        } else {
            let val_start = i;
            while i < len && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim().to_string()
        };

        if !key.is_empty() {
            map.insert(key, val);
        }
    }

    map
}

fn parse_ext_x_key(attrs: &HashMap<String, String>, base_url: &Url) -> Result<ActiveKey, Fault> {
    let method = attrs
        .get("METHOD")
        .map(|s| s.trim().to_ascii_uppercase())
        .unwrap_or_else(|| "NONE".to_string());

    let key_format = attrs.get("KEYFORMAT").cloned();

    match method.as_str() {
        "NONE" => Ok(ActiveKey::None),
        "AES-128" => {
            if let Some(ref kf) = key_format
                && !kf.eq_ignore_ascii_case("identity")
                && let Some(sys) = DrmSystem::from_scheme_uri(kf)
            {
                return Ok(ActiveKey::Drm { system: sys });
            }
            let uri_raw = attrs.get("URI").ok_or_else(|| {
                Fault::new(
                    "INVALID_MANIFEST",
                    "#EXT-X-KEY METHOD=AES-128 missing URI",
                    false,
                )
            })?;
            let key_uri = resolve_url(base_url, uri_raw)?;
            let explicit_iv = match attrs.get("IV") {
                Some(iv_str) => Some(parse_hls_iv(iv_str)?),
                None => None,
            };
            Ok(ActiveKey::Aes128 {
                key_uri,
                explicit_iv,
                key_format,
            })
        }
        "SAMPLE-AES" | "SAMPLE-AES-CTR" | "SAMPLE-AES-CENC" => {
            let system = key_format
                .as_deref()
                .and_then(DrmSystem::from_scheme_uri)
                .unwrap_or(if method == "SAMPLE-AES-CENC" {
                    DrmSystem::Cenc
                } else {
                    DrmSystem::SampleAes
                });
            Ok(ActiveKey::Drm { system })
        }
        _ => Ok(ActiveKey::Drm {
            system: key_format
                .as_deref()
                .and_then(DrmSystem::from_scheme_uri)
                .unwrap_or(DrmSystem::Unknown),
        }),
    }
}

fn active_key_to_segment_encryption(active: &ActiveKey, media_sequence: u64) -> SegmentEncryption {
    match active {
        ActiveKey::None => SegmentEncryption::None,
        ActiveKey::Aes128 {
            key_uri,
            explicit_iv,
            key_format,
        } => SegmentEncryption::Aes128 {
            key_uri: key_uri.clone(),
            iv: explicit_iv.unwrap_or_else(|| derive_hls_sequence_iv(media_sequence)),
            key_format: key_format.clone(),
        },
        ActiveKey::Drm { system } => SegmentEncryption::Drm { system: *system },
    }
}

fn parse_hls_byterange(raw: &str, prev_end: Option<u64>) -> Result<ByteRange, Fault> {
    let trimmed = raw.trim().trim_matches('"');
    let (len_str, off_opt) = match trimmed.split_once('@') {
        Some((l, o)) => (l, Some(o)),
        None => (trimmed, None),
    };
    let length: u64 = len_str.trim().parse().map_err(|_| {
        Fault::new(
            "INVALID_MANIFEST",
            format!("Invalid #EXT-X-BYTERANGE length: {raw}"),
            false,
        )
    })?;
    let offset = match off_opt {
        Some(o) => o.trim().parse::<u64>().map_err(|_| {
            Fault::new(
                "INVALID_MANIFEST",
                format!("Invalid #EXT-X-BYTERANGE offset: {raw}"),
                false,
            )
        })?,
        None => prev_end.ok_or_else(|| {
            Fault::new(
                "INVALID_MANIFEST",
                "#EXT-X-BYTERANGE omitted offset without preceding byterange",
                false,
            )
        })?,
    };
    Ok(ByteRange { offset, length })
}

fn parse_resolution(raw: &str) -> Option<(u32, u32)> {
    let (w, h) = raw.trim().split_once('x').or_else(|| raw.trim().split_once('X'))?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

fn resolve_url(base: &Url, relative: &str) -> Result<Url, Fault> {
    base.join(relative.trim()).map_err(|e| {
        Fault::new(
            "INVALID_MANIFEST",
            format!("Failed to resolve HLS URL '{relative}': {e}"),
            false,
        )
    })
}

fn infer_container_from_uri(uri: &Url) -> SegmentContainer {
    let path = uri.path().to_ascii_lowercase();
    if path.ends_with(".m4s")
        || path.ends_with(".mp4")
        || path.ends_with(".m4a")
        || path.ends_with(".m4v")
        || path.ends_with(".cmfv")
        || path.ends_with(".cmfa")
    {
        SegmentContainer::Fmp4
    } else if path.ends_with(".webm") {
        SegmentContainer::Webm
    } else if path.ends_with(".vtt") || path.ends_with(".webvtt") {
        SegmentContainer::WebVtt
    } else {
        SegmentContainer::MpegTs
    }
}

fn infer_media_playlist_role(media: &HlsMediaPlaylist) -> TrackRole {
    if media.segment_container == SegmentContainer::WebVtt {
        TrackRole::Subtitle
    } else {
        TrackRole::Muxed
    }
}

fn is_audio_only_codecs(codecs: &str) -> bool {
    let parts: Vec<String> = codecs
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    !parts.is_empty()
        && parts.iter().all(|c| {
            c.starts_with("mp4a")
                || c.starts_with("ac-3")
                || c.starts_with("ec-3")
                || c.starts_with("opus")
                || c.starts_with("vorbis")
                || c.starts_with("flac")
                || c.starts_with("alac")
        })
}

fn extract_audio_codec(codecs: &str) -> Option<String> {
    codecs.split(',').map(str::trim).find_map(|c| {
        let l = c.to_ascii_lowercase();
        if l.starts_with("mp4a")
            || l.starts_with("ac-3")
            || l.starts_with("ec-3")
            || l.starts_with("opus")
            || l.starts_with("vorbis")
            || l.starts_with("flac")
            || l.starts_with("alac")
        {
            Some(c.to_string())
        } else {
            None
        }
    })
}

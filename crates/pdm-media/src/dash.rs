//! Pure-Rust ISO/IEC 23009-1 MPEG-DASH (`.mpd`) XML parser.
//!
//! Supports `<Period>`, `<AdaptationSet>`, `<Representation>`, `<ContentProtection>` DRM
//! detection, `<SupplementalProperty>`/`<EssentialProperty>` HDR detection, hierarchical
//! `<BaseURL>` and attribute inheritance, and all three DASH addressing modes:
//! `<SegmentTemplate>` (`$Number$`, `$Time$`, `<SegmentTimeline>` with `r` repeats),
//! `<SegmentList>`, and `<SegmentBase>`.

use std::collections::HashMap;
use std::sync::Arc;

use pdm_core::Fault;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use url::Url;

use crate::model::{
    ByteRange, DrmSystem, EncryptionKind, InitSegment, MAX_MANIFEST_TRACKS,
    MAX_REMOTE_MANIFEST_BYTES, MAX_TRACK_SEGMENTS, MediaProbe, MediaProtocol, Period, RationalTime,
    SegmentContainer, SegmentEncryption, SegmentRef, Track, TrackRole, build_variants,
    codec_indicates_hdr, parse_fps_milli,
};

const MAX_XML_DEPTH: usize = 32;
const MAX_XML_NODES: usize = 100_000;

#[derive(Clone, Debug, Default)]
struct TimelineEntry {
    t: Option<u64>,
    d: u64,
    r: i64,
}

#[derive(Clone, Debug, Default)]
struct RawSegmentTemplate {
    media: Option<String>,
    initialization: Option<String>,
    timescale: Option<u64>,
    duration: Option<u64>,
    start_number: Option<u64>,
    presentation_time_offset: Option<u64>,
    timeline: Vec<TimelineEntry>,
}

impl RawSegmentTemplate {
    fn merge_from(&mut self, child: &RawSegmentTemplate) {
        if child.media.is_some() {
            self.media = child.media.clone();
        }
        if child.initialization.is_some() {
            self.initialization = child.initialization.clone();
        }
        if child.timescale.is_some() {
            self.timescale = child.timescale;
        }
        if child.duration.is_some() {
            self.duration = child.duration;
        }
        if child.start_number.is_some() {
            self.start_number = child.start_number;
        }
        if child.presentation_time_offset.is_some() {
            self.presentation_time_offset = child.presentation_time_offset;
        }
        if !child.timeline.is_empty() {
            self.timeline = child.timeline.clone();
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RawInit {
    source_url: Option<String>,
    range: Option<ByteRange>,
}

#[derive(Clone, Debug, Default)]
struct RawSegmentUrl {
    media: Option<String>,
    media_range: Option<ByteRange>,
}

#[derive(Clone, Debug, Default)]
struct RawSegmentList {
    timescale: Option<u64>,
    duration: Option<u64>,
    start_number: Option<u64>,
    initialization: Option<RawInit>,
    timeline: Vec<TimelineEntry>,
    urls: Vec<RawSegmentUrl>,
}

impl RawSegmentList {
    fn merge_from(&mut self, child: &RawSegmentList) {
        if child.timescale.is_some() {
            self.timescale = child.timescale;
        }
        if child.duration.is_some() {
            self.duration = child.duration;
        }
        if child.start_number.is_some() {
            self.start_number = child.start_number;
        }
        if child.initialization.is_some() {
            self.initialization = child.initialization.clone();
        }
        if !child.timeline.is_empty() {
            self.timeline = child.timeline.clone();
        }
        if !child.urls.is_empty() {
            self.urls = child.urls.clone();
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RawSegmentBase {
    timescale: Option<u64>,
    index_range: Option<ByteRange>,
    initialization: Option<RawInit>,
}

impl RawSegmentBase {
    fn merge_from(&mut self, child: &RawSegmentBase) {
        if child.timescale.is_some() {
            self.timescale = child.timescale;
        }
        if child.index_range.is_some() {
            self.index_range = child.index_range;
        }
        if child.initialization.is_some() {
            self.initialization = child.initialization.clone();
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RawRepresentation {
    id: Option<String>,
    bandwidth: Option<u64>,
    codecs: Option<String>,
    mime_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    frame_rate: Option<String>,
    label: Option<String>,
    base_urls: Vec<String>,
    drm_systems: Vec<DrmSystem>,
    hdr: bool,
    segment_template: Option<RawSegmentTemplate>,
    segment_list: Option<RawSegmentList>,
    segment_base: Option<RawSegmentBase>,
}

#[derive(Clone, Debug, Default)]
struct RawAdaptationSet {
    id: Option<String>,
    content_type: Option<String>,
    mime_type: Option<String>,
    codecs: Option<String>,
    lang: Option<String>,
    label: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    frame_rate: Option<String>,
    role: Option<String>,
    base_urls: Vec<String>,
    drm_systems: Vec<DrmSystem>,
    hdr: bool,
    segment_template: Option<RawSegmentTemplate>,
    segment_list: Option<RawSegmentList>,
    segment_base: Option<RawSegmentBase>,
    representations: Vec<RawRepresentation>,
}

#[derive(Clone, Debug, Default)]
struct RawPeriod {
    id: Option<String>,
    start: Option<RationalTime>,
    duration: Option<RationalTime>,
    base_urls: Vec<String>,
    segment_template: Option<RawSegmentTemplate>,
    segment_list: Option<RawSegmentList>,
    segment_base: Option<RawSegmentBase>,
    adaptation_sets: Vec<RawAdaptationSet>,
}

#[derive(Clone, Debug, Default)]
struct RawMpd {
    is_live: bool,
    media_presentation_duration: Option<RationalTime>,
    base_urls: Vec<String>,
    periods: Vec<RawPeriod>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerCtx {
    Root,
    Mpd,
    Period,
    AdaptationSet,
    Representation,
    SegmentTemplate,
    SegmentTimeline,
    SegmentList,
    SegmentBase,
    BaseUrl,
    Label,
    Other,
}

/// Parses an MPEG-DASH `.mpd` XML document into a unified `MediaProbe`.
pub fn parse_dash_manifest(body: &str, base_url: &Url) -> Result<MediaProbe, Fault> {
    if body.len() > MAX_REMOTE_MANIFEST_BYTES {
        return Err(Fault::new(
            "PAYLOAD_TOO_LARGE",
            "DASH MPD exceeds 2 MiB safety limit",
            false,
        ));
    }

    let cleaned = body.strip_prefix('\u{feff}').unwrap_or(body);
    let raw = parse_xml_mpd(cleaned)?;
    build_presentation(raw, base_url)
}

fn parse_xml_mpd(xml: &str) -> Result<RawMpd, Fault> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut mpd = RawMpd::default();
    let mut saw_mpd = false;
    let mut stack: Vec<ContainerCtx> = vec![ContainerCtx::Root];
    let mut node_count: usize = 0;

    let mut cur_period: Option<RawPeriod> = None;
    let mut cur_as: Option<RawAdaptationSet> = None;
    let mut cur_rep: Option<RawRepresentation> = None;
    let mut cur_seg_tpl: Option<RawSegmentTemplate> = None;
    let mut cur_seg_list: Option<RawSegmentList> = None;
    let mut cur_seg_base: Option<RawSegmentBase> = None;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                node_count += 1;
                if node_count > MAX_XML_NODES {
                    return Err(Fault::new(
                        "INVALID_MANIFEST",
                        "DASH MPD exceeds maximum XML node budget",
                        false,
                    ));
                }
                if stack.len() >= MAX_XML_DEPTH {
                    return Err(Fault::new(
                        "INVALID_MANIFEST",
                        "DASH MPD exceeds maximum XML nesting depth",
                        false,
                    ));
                }
                let local = local_name(e.name().as_ref());
                let attrs = extract_attrs(e)?;
                let parent = *stack.last().unwrap_or(&ContainerCtx::Root);
                let next_ctx = handle_open_tag(
                    &local,
                    &attrs,
                    parent,
                    &mut saw_mpd,
                    &mut mpd,
                    &mut cur_period,
                    &mut cur_as,
                    &mut cur_rep,
                    &mut cur_seg_tpl,
                    &mut cur_seg_list,
                    &mut cur_seg_base,
                    &mut text_buf,
                )?;
                stack.push(next_ctx);
            }
            Ok(Event::Empty(ref e)) => {
                node_count += 1;
                if node_count > MAX_XML_NODES {
                    return Err(Fault::new(
                        "INVALID_MANIFEST",
                        "DASH MPD exceeds maximum XML node budget",
                        false,
                    ));
                }
                let local = local_name(e.name().as_ref());
                let attrs = extract_attrs(e)?;
                let parent = *stack.last().unwrap_or(&ContainerCtx::Root);
                let opened = handle_open_tag(
                    &local,
                    &attrs,
                    parent,
                    &mut saw_mpd,
                    &mut mpd,
                    &mut cur_period,
                    &mut cur_as,
                    &mut cur_rep,
                    &mut cur_seg_tpl,
                    &mut cur_seg_list,
                    &mut cur_seg_base,
                    &mut text_buf,
                )?;
                handle_close_tag(
                    opened,
                    parent,
                    &mut mpd,
                    &mut cur_period,
                    &mut cur_as,
                    &mut cur_rep,
                    &mut cur_seg_tpl,
                    &mut cur_seg_list,
                    &mut cur_seg_base,
                    &mut text_buf,
                );
            }
            Ok(Event::Text(ref e)) => {
                if matches!(
                    stack.last(),
                    Some(ContainerCtx::BaseUrl | ContainerCtx::Label)
                ) && let Ok(t) = e.unescape()
                {
                    text_buf.push_str(&t);
                }
            }
            Ok(Event::CData(ref e)) => {
                if matches!(
                    stack.last(),
                    Some(ContainerCtx::BaseUrl | ContainerCtx::Label)
                ) && let Ok(t) = std::str::from_utf8(e.as_ref())
                {
                    text_buf.push_str(t);
                }
            }
            Ok(Event::End(_)) => {
                if let Some(closing) = stack.pop() {
                    let parent = *stack.last().unwrap_or(&ContainerCtx::Root);
                    handle_close_tag(
                        closing,
                        parent,
                        &mut mpd,
                        &mut cur_period,
                        &mut cur_as,
                        &mut cur_rep,
                        &mut cur_seg_tpl,
                        &mut cur_seg_list,
                        &mut cur_seg_base,
                        &mut text_buf,
                    );
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(Fault::new(
                    "INVALID_MANIFEST",
                    format!("Malformed DASH MPD XML: {err}"),
                    false,
                ));
            }
            _ => {}
        }
    }

    if !saw_mpd {
        return Err(Fault::new(
            "INVALID_MANIFEST",
            "XML document does not contain a root <MPD> element",
            false,
        ));
    }

    Ok(mpd)
}

#[allow(clippy::too_many_arguments)]
fn handle_open_tag(
    local: &str,
    attrs: &HashMap<String, String>,
    parent: ContainerCtx,
    saw_mpd: &mut bool,
    mpd: &mut RawMpd,
    cur_period: &mut Option<RawPeriod>,
    cur_as: &mut Option<RawAdaptationSet>,
    cur_rep: &mut Option<RawRepresentation>,
    cur_seg_tpl: &mut Option<RawSegmentTemplate>,
    cur_seg_list: &mut Option<RawSegmentList>,
    cur_seg_base: &mut Option<RawSegmentBase>,
    text_buf: &mut String,
) -> Result<ContainerCtx, Fault> {
    match local {
        "MPD" => {
            *saw_mpd = true;
            if let Some(t) = attrs.get("type") {
                mpd.is_live = t.eq_ignore_ascii_case("dynamic");
            }
            if let Some(dur) = attrs.get("mediaPresentationDuration") {
                mpd.media_presentation_duration = RationalTime::parse_iso8601_duration(dur);
            }
            Ok(ContainerCtx::Mpd)
        }
        "Period" if parent == ContainerCtx::Mpd => {
            let mut p = RawPeriod {
                id: attrs.get("id").cloned(),
                ..Default::default()
            };
            if let Some(s) = attrs.get("start") {
                p.start = RationalTime::parse_iso8601_duration(s);
            }
            if let Some(d) = attrs.get("duration") {
                p.duration = RationalTime::parse_iso8601_duration(d);
            }
            *cur_period = Some(p);
            Ok(ContainerCtx::Period)
        }
        "AdaptationSet" if parent == ContainerCtx::Period => {
            let a = RawAdaptationSet {
                id: attrs.get("id").cloned(),
                content_type: attrs.get("contentType").cloned(),
                mime_type: attrs.get("mimeType").cloned(),
                codecs: attrs.get("codecs").cloned(),
                lang: attrs.get("lang").cloned(),
                label: attrs.get("label").cloned(),
                width: attrs.get("width").and_then(|v| v.parse().ok()),
                height: attrs.get("height").and_then(|v| v.parse().ok()),
                frame_rate: attrs.get("frameRate").cloned(),
                ..Default::default()
            };
            *cur_as = Some(a);
            Ok(ContainerCtx::AdaptationSet)
        }
        "Representation" if parent == ContainerCtx::AdaptationSet => {
            let r = RawRepresentation {
                id: attrs.get("id").cloned(),
                bandwidth: attrs.get("bandwidth").and_then(|v| v.parse().ok()),
                codecs: attrs.get("codecs").cloned(),
                mime_type: attrs.get("mimeType").cloned(),
                width: attrs.get("width").and_then(|v| v.parse().ok()),
                height: attrs.get("height").and_then(|v| v.parse().ok()),
                frame_rate: attrs.get("frameRate").cloned(),
                label: attrs.get("label").cloned(),
                ..Default::default()
            };
            *cur_rep = Some(r);
            Ok(ContainerCtx::Representation)
        }
        "BaseURL" => {
            text_buf.clear();
            Ok(ContainerCtx::BaseUrl)
        }
        "Label" => {
            text_buf.clear();
            Ok(ContainerCtx::Label)
        }
        "Role" if parent == ContainerCtx::AdaptationSet => {
            if let Some(as_ref) = cur_as.as_mut()
                && let Some(val) = attrs.get("value")
            {
                as_ref.role = Some(val.clone());
            }
            Ok(ContainerCtx::Other)
        }
        "ContentProtection" => {
            let detected = detect_dash_drm(attrs);
            if let Some(sys) = detected {
                match parent {
                    ContainerCtx::Representation => {
                        if let Some(r) = cur_rep.as_mut()
                            && !r.drm_systems.contains(&sys)
                        {
                            r.drm_systems.push(sys);
                        }
                    }
                    ContainerCtx::AdaptationSet => {
                        if let Some(a) = cur_as.as_mut()
                            && !a.drm_systems.contains(&sys)
                        {
                            a.drm_systems.push(sys);
                        }
                    }
                    _ => {}
                }
            }
            Ok(ContainerCtx::Other)
        }
        "SupplementalProperty" | "EssentialProperty" => {
            if is_hdr_property(attrs) {
                match parent {
                    ContainerCtx::Representation => {
                        if let Some(r) = cur_rep.as_mut() {
                            r.hdr = true;
                        }
                    }
                    ContainerCtx::AdaptationSet => {
                        if let Some(a) = cur_as.as_mut() {
                            a.hdr = true;
                        }
                    }
                    _ => {}
                }
            }
            Ok(ContainerCtx::Other)
        }
        "SegmentTemplate" => {
            let tpl = RawSegmentTemplate {
                media: attrs.get("media").cloned(),
                initialization: attrs.get("initialization").cloned(),
                timescale: attrs.get("timescale").and_then(|v| v.parse().ok()),
                duration: attrs.get("duration").and_then(|v| v.parse().ok()),
                start_number: attrs.get("startNumber").and_then(|v| v.parse().ok()),
                presentation_time_offset: attrs
                    .get("presentationTimeOffset")
                    .and_then(|v| v.parse().ok()),
                timeline: Vec::new(),
            };
            *cur_seg_tpl = Some(tpl);
            Ok(ContainerCtx::SegmentTemplate)
        }
        "SegmentList" => {
            let list = RawSegmentList {
                timescale: attrs.get("timescale").and_then(|v| v.parse().ok()),
                duration: attrs.get("duration").and_then(|v| v.parse().ok()),
                start_number: attrs.get("startNumber").and_then(|v| v.parse().ok()),
                initialization: None,
                timeline: Vec::new(),
                urls: Vec::new(),
            };
            *cur_seg_list = Some(list);
            Ok(ContainerCtx::SegmentList)
        }
        "SegmentBase" => {
            let sb = RawSegmentBase {
                timescale: attrs.get("timescale").and_then(|v| v.parse().ok()),
                index_range: attrs
                    .get("indexRange")
                    .and_then(|v| ByteRange::parse_inclusive_dash(v)),
                initialization: None,
            };
            *cur_seg_base = Some(sb);
            Ok(ContainerCtx::SegmentBase)
        }
        "SegmentTimeline"
            if matches!(
                parent,
                ContainerCtx::SegmentTemplate | ContainerCtx::SegmentList
            ) =>
        {
            Ok(ContainerCtx::SegmentTimeline)
        }
        "S" if parent == ContainerCtx::SegmentTimeline => {
            if let Some(d) = attrs.get("d").and_then(|v| v.parse::<u64>().ok()) {
                let entry = TimelineEntry {
                    t: attrs.get("t").and_then(|v| v.parse::<u64>().ok()),
                    d,
                    r: attrs
                        .get("r")
                        .and_then(|v| v.parse::<i64>().ok())
                        .unwrap_or(0),
                };
                if let Some(tpl) = cur_seg_tpl.as_mut() {
                    tpl.timeline.push(entry);
                } else if let Some(list) = cur_seg_list.as_mut() {
                    list.timeline.push(entry);
                }
            }
            Ok(ContainerCtx::Other)
        }
        "Initialization" | "Initialisation" => {
            let init = RawInit {
                source_url: attrs.get("sourceURL").cloned(),
                range: attrs
                    .get("range")
                    .and_then(|v| ByteRange::parse_inclusive_dash(v)),
            };
            match parent {
                ContainerCtx::SegmentList => {
                    if let Some(list) = cur_seg_list.as_mut() {
                        list.initialization = Some(init);
                    }
                }
                ContainerCtx::SegmentBase => {
                    if let Some(sb) = cur_seg_base.as_mut() {
                        sb.initialization = Some(init);
                    }
                }
                _ => {}
            }
            Ok(ContainerCtx::Other)
        }
        "SegmentURL" if parent == ContainerCtx::SegmentList => {
            if let Some(list) = cur_seg_list.as_mut() {
                list.urls.push(RawSegmentUrl {
                    media: attrs.get("media").cloned(),
                    media_range: attrs
                        .get("mediaRange")
                        .and_then(|v| ByteRange::parse_inclusive_dash(v)),
                });
            }
            Ok(ContainerCtx::Other)
        }
        _ => Ok(ContainerCtx::Other),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_close_tag(
    closing: ContainerCtx,
    parent: ContainerCtx,
    mpd: &mut RawMpd,
    cur_period: &mut Option<RawPeriod>,
    cur_as: &mut Option<RawAdaptationSet>,
    cur_rep: &mut Option<RawRepresentation>,
    cur_seg_tpl: &mut Option<RawSegmentTemplate>,
    cur_seg_list: &mut Option<RawSegmentList>,
    cur_seg_base: &mut Option<RawSegmentBase>,
    text_buf: &mut String,
) {
    match closing {
        ContainerCtx::BaseUrl => {
            let val = text_buf.trim().to_string();
            text_buf.clear();
            if !val.is_empty() {
                match parent {
                    ContainerCtx::Mpd => mpd.base_urls.push(val),
                    ContainerCtx::Period => {
                        if let Some(p) = cur_period.as_mut() {
                            p.base_urls.push(val);
                        }
                    }
                    ContainerCtx::AdaptationSet => {
                        if let Some(a) = cur_as.as_mut() {
                            a.base_urls.push(val);
                        }
                    }
                    ContainerCtx::Representation => {
                        if let Some(r) = cur_rep.as_mut() {
                            r.base_urls.push(val);
                        }
                    }
                    _ => {}
                }
            }
        }
        ContainerCtx::Label => {
            let val = text_buf.trim().to_string();
            text_buf.clear();
            if !val.is_empty() {
                match parent {
                    ContainerCtx::AdaptationSet => {
                        if let Some(a) = cur_as.as_mut() {
                            a.label = Some(val);
                        }
                    }
                    ContainerCtx::Representation => {
                        if let Some(r) = cur_rep.as_mut() {
                            r.label = Some(val);
                        }
                    }
                    _ => {}
                }
            }
        }
        ContainerCtx::SegmentTemplate => {
            if let Some(tpl) = cur_seg_tpl.take() {
                match parent {
                    ContainerCtx::Period => {
                        if let Some(p) = cur_period.as_mut() {
                            p.segment_template = Some(tpl);
                        }
                    }
                    ContainerCtx::AdaptationSet => {
                        if let Some(a) = cur_as.as_mut() {
                            a.segment_template = Some(tpl);
                        }
                    }
                    ContainerCtx::Representation => {
                        if let Some(r) = cur_rep.as_mut() {
                            r.segment_template = Some(tpl);
                        }
                    }
                    _ => {}
                }
            }
        }
        ContainerCtx::SegmentList => {
            if let Some(list) = cur_seg_list.take() {
                match parent {
                    ContainerCtx::Period => {
                        if let Some(p) = cur_period.as_mut() {
                            p.segment_list = Some(list);
                        }
                    }
                    ContainerCtx::AdaptationSet => {
                        if let Some(a) = cur_as.as_mut() {
                            a.segment_list = Some(list);
                        }
                    }
                    ContainerCtx::Representation => {
                        if let Some(r) = cur_rep.as_mut() {
                            r.segment_list = Some(list);
                        }
                    }
                    _ => {}
                }
            }
        }
        ContainerCtx::SegmentBase => {
            if let Some(sb) = cur_seg_base.take() {
                match parent {
                    ContainerCtx::Period => {
                        if let Some(p) = cur_period.as_mut() {
                            p.segment_base = Some(sb);
                        }
                    }
                    ContainerCtx::AdaptationSet => {
                        if let Some(a) = cur_as.as_mut() {
                            a.segment_base = Some(sb);
                        }
                    }
                    ContainerCtx::Representation => {
                        if let Some(r) = cur_rep.as_mut() {
                            r.segment_base = Some(sb);
                        }
                    }
                    _ => {}
                }
            }
        }
        ContainerCtx::Representation => {
            if let Some(rep) = cur_rep.take()
                && let Some(a) = cur_as.as_mut()
            {
                a.representations.push(rep);
            }
        }
        ContainerCtx::AdaptationSet => {
            if let Some(a) = cur_as.take()
                && let Some(p) = cur_period.as_mut()
            {
                p.adaptation_sets.push(a);
            }
        }
        ContainerCtx::Period => {
            if let Some(p) = cur_period.take() {
                mpd.periods.push(p);
            }
        }
        _ => {}
    }
}

fn build_presentation(raw: RawMpd, manifest_url: &Url) -> Result<MediaProbe, Fault> {
    let mpd_base = resolve_base_urls(manifest_url, &raw.base_urls)?;
    let mut periods = Vec::with_capacity(raw.periods.len());
    let mut all_tracks = Vec::new();
    let mut all_drm: Vec<DrmSystem> = Vec::new();

    for (p_idx, raw_p) in raw.periods.iter().enumerate() {
        let period_start = raw_p.start.unwrap_or(RationalTime::ZERO);
        let period_duration = raw_p
            .duration
            .or_else(|| {
                raw.periods
                    .get(p_idx + 1)
                    .and_then(|next| next.start)
                    .map(|next_start| {
                        let diff = next_start
                            .to_micros()
                            .saturating_sub(period_start.to_micros());
                        RationalTime::from_micros(diff)
                    })
            })
            .or_else(|| {
                raw.media_presentation_duration.map(|total| {
                    let rem = total.to_micros().saturating_sub(period_start.to_micros());
                    RationalTime::from_micros(rem)
                })
            });

        let period_base = resolve_base_urls(&mpd_base, &raw_p.base_urls)?;
        let mut period_tracks = Vec::new();

        for (as_idx, raw_as) in raw_p.adaptation_sets.iter().enumerate() {
            let as_base = resolve_base_urls(&period_base, &raw_as.base_urls)?;

            for (rep_idx, raw_rep) in raw_as.representations.iter().enumerate() {
                if all_tracks.len() >= MAX_MANIFEST_TRACKS {
                    break;
                }
                let rep_base = resolve_base_urls(&as_base, &raw_rep.base_urls)?;

                let rep_id = raw_rep
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("p{p_idx}_a{as_idx}_r{rep_idx}"));
                let mime_type = raw_rep
                    .mime_type
                    .clone()
                    .or_else(|| raw_as.mime_type.clone());
                let codecs = raw_rep.codecs.clone().or_else(|| raw_as.codecs.clone());
                let width = raw_rep.width.or(raw_as.width);
                let height = raw_rep.height.or(raw_as.height);
                let fps_milli = raw_rep
                    .frame_rate
                    .as_deref()
                    .or(raw_as.frame_rate.as_deref())
                    .and_then(parse_fps_milli);

                let role = infer_dash_role(
                    raw_as.content_type.as_deref(),
                    mime_type.as_deref(),
                    codecs.as_deref(),
                    width,
                    height,
                );
                let seg_container =
                    infer_dash_container(mime_type.as_deref(), codecs.as_deref(), role);

                let mut drm_list = raw_as.drm_systems.clone();
                for sys in &raw_rep.drm_systems {
                    if !drm_list.contains(sys) {
                        drm_list.push(*sys);
                    }
                }
                for sys in &drm_list {
                    if !all_drm.contains(sys) {
                        all_drm.push(*sys);
                    }
                }
                let primary_drm = select_primary_drm(&drm_list);
                let is_drm = primary_drm.is_some();
                let encryption = if is_drm {
                    EncryptionKind::Drm
                } else {
                    EncryptionKind::None
                };
                let seg_enc = match primary_drm {
                    Some(system) => SegmentEncryption::Drm { system },
                    None => SegmentEncryption::None,
                };

                let hdr = raw_as.hdr
                    || raw_rep.hdr
                    || codecs.as_deref().is_some_and(codec_indicates_hdr);

                // Merge inherited addressing models (Period -> AdaptationSet -> Representation)
                let merged_tpl = merge_opt_template(
                    raw_p.segment_template.as_ref(),
                    raw_as.segment_template.as_ref(),
                    raw_rep.segment_template.as_ref(),
                );
                let merged_list = merge_opt_list(
                    raw_p.segment_list.as_ref(),
                    raw_as.segment_list.as_ref(),
                    raw_rep.segment_list.as_ref(),
                );
                let merged_base = merge_opt_base(
                    raw_p.segment_base.as_ref(),
                    raw_as.segment_base.as_ref(),
                    raw_rep.segment_base.as_ref(),
                );

                let (segments, computed_dur) = if let Some(tpl) = merged_tpl {
                    expand_segment_template(
                        &tpl,
                        &rep_base,
                        &rep_id,
                        raw_rep.bandwidth.unwrap_or(0),
                        period_duration,
                        &seg_enc,
                    )?
                } else if let Some(list) = merged_list {
                    expand_segment_list(&list, &rep_base, period_duration, &seg_enc)?
                } else if let Some(sb) = merged_base {
                    expand_segment_base(&sb, &rep_base, period_duration, &seg_enc)?
                } else {
                    // Single-file representation using BaseURL directly
                    let seg = SegmentRef {
                        ordinal: 0,
                        media_sequence: 0,
                        discontinuity_epoch: 0,
                        uri: rep_base.clone(),
                        byte_range: None,
                        init: None,
                        start_time: RationalTime::ZERO,
                        duration: period_duration.unwrap_or(RationalTime::ZERO),
                        encryption: seg_enc.clone(),
                    };
                    (vec![seg], period_duration)
                };

                let track_dur = computed_dur.or(period_duration);
                let label = raw_rep.label.clone().or_else(|| raw_as.label.clone());
                let is_default = raw_as
                    .role
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case("main"))
                    || (as_idx == 0 && rep_idx == 0);

                let mut track = Track {
                    id: rep_id,
                    role,
                    label,
                    codec: codecs,
                    mime_type,
                    language: raw_as.lang.clone(),
                    width,
                    height,
                    fps_milli,
                    hdr,
                    bitrate_bps: raw_rep.bandwidth,
                    duration: track_dur,
                    estimated_bytes: None,
                    is_drm,
                    drm_system: primary_drm,
                    encryption,
                    segment_container: seg_container,
                    playlist_uri: None,
                    segment_count: Some(segments.len() as u64),
                    segments,
                    audio_group_id: None,
                    subtitle_group_id: None,
                    group_id: raw_as.id.clone(),
                    is_default,
                };
                track.estimated_bytes = track.compute_estimated_bytes();
                if track.label.is_none() {
                    track.label = Some(track.display_label());
                }

                period_tracks.push(track.clone());
                all_tracks.push(track);
            }
        }

        periods.push(Period {
            id: raw_p.id.clone().or_else(|| Some(p_idx.to_string())),
            start: period_start,
            duration: period_duration,
            tracks: period_tracks,
        });
    }

    // Sort video tracks highest resolution/bitrate first while preserving audio/subtitle order
    all_tracks.sort_by(|a, b| {
        let rank = |r: TrackRole| match r {
            TrackRole::Video => 0,
            TrackRole::Muxed => 1,
            TrackRole::Audio => 2,
            TrackRole::Subtitle => 3,
        };
        rank(a.role)
            .cmp(&rank(b.role))
            .then_with(|| b.height.unwrap_or(0).cmp(&a.height.unwrap_or(0)))
            .then_with(|| b.bitrate_bps.unwrap_or(0).cmp(&a.bitrate_bps.unwrap_or(0)))
    });

    let total_duration = raw.media_presentation_duration.or_else(|| {
        all_tracks
            .iter()
            .filter_map(|t| t.duration)
            .max_by_key(|d| d.to_micros())
    });
    let duration_ms = total_duration.map(|d| d.to_millis());
    let variants = build_variants(&all_tracks);
    let is_drm = !all_drm.is_empty() || all_tracks.iter().any(|t| t.is_drm);
    let fingerprint =
        MediaProbe::compute_fingerprint(MediaProtocol::Dash, raw.is_live, duration_ms, &all_tracks);

    Ok(MediaProbe {
        protocol: MediaProtocol::Dash,
        base_url: mpd_base,
        is_live: raw.is_live,
        duration: total_duration,
        duration_ms,
        fingerprint,
        is_drm,
        drm_systems: all_drm,
        periods,
        tracks: all_tracks,
        variants,
    })
}

fn expand_segment_template(
    tpl: &RawSegmentTemplate,
    base_url: &Url,
    rep_id: &str,
    bandwidth: u64,
    period_duration: Option<RationalTime>,
    seg_enc: &SegmentEncryption,
) -> Result<(Vec<SegmentRef>, Option<RationalTime>), Fault> {
    let timescale = tpl.timescale.unwrap_or(1).max(1);
    let start_number = tpl.start_number.unwrap_or(1);

    let init = match &tpl.initialization {
        Some(init_tpl) => {
            let expanded = expand_dash_template(init_tpl, rep_id, start_number, bandwidth, 0);
            let uri = join_url(base_url, &expanded)?;
            Some(Arc::new(InitSegment {
                uri,
                byte_range: None,
                encryption: seg_enc.clone(),
            }))
        }
        None => None,
    };

    let Some(media_tpl) = tpl.media.as_deref() else {
        return Ok((Vec::new(), period_duration));
    };

    let mut segments = Vec::new();
    let mut total_ticks: u64 = 0;

    if !tpl.timeline.is_empty() {
        let period_end_ticks = period_duration.map(|d| d.rescale(timescale).ticks);
        let mut cur_t: u64 = 0;
        let mut cur_num: u64 = start_number;

        for (entry_idx, entry) in tpl.timeline.iter().enumerate() {
            if let Some(t) = entry.t {
                cur_t = t;
            }
            if entry.d == 0 {
                continue;
            }
            let repeat_count: usize = if entry.r >= 0 {
                (entry.r as usize).saturating_add(1)
            } else {
                // r < 0 means repeat until next S@t or end of period
                let next_t = tpl
                    .timeline
                    .get(entry_idx + 1)
                    .and_then(|next| next.t)
                    .or(period_end_ticks);
                match next_t {
                    Some(end_t) if end_t > cur_t => {
                        let span = end_t - cur_t;
                        usize::try_from(span.div_ceil(entry.d)).unwrap_or(MAX_TRACK_SEGMENTS)
                    }
                    _ => 1,
                }
            };

            let capped = repeat_count.min(MAX_TRACK_SEGMENTS.saturating_sub(segments.len()));
            for _ in 0..capped {
                let expanded =
                    expand_dash_template(media_tpl, rep_id, cur_num, bandwidth, cur_t);
                let uri = join_url(base_url, &expanded)?;
                let ordinal = segments.len() as u64;
                segments.push(SegmentRef {
                    ordinal,
                    media_sequence: cur_num,
                    discontinuity_epoch: 0,
                    uri,
                    byte_range: None,
                    init: init.clone(),
                    start_time: RationalTime::new(cur_t, timescale),
                    duration: RationalTime::new(entry.d, timescale),
                    encryption: seg_enc.clone(),
                });
                cur_t = cur_t.saturating_add(entry.d);
                total_ticks = total_ticks.saturating_add(entry.d);
                cur_num = cur_num.saturating_add(1);
            }
        }
    } else if let Some(dur) = tpl.duration
        && dur > 0
    {
        let period_ticks = period_duration
            .map(|d| d.rescale(timescale).ticks)
            .unwrap_or(dur);
        let count = usize::try_from(period_ticks.div_ceil(dur))
            .unwrap_or(MAX_TRACK_SEGMENTS)
            .min(MAX_TRACK_SEGMENTS);

        for i in 0..count {
            let num = start_number.saturating_add(i as u64);
            let t = (i as u64).saturating_mul(dur);
            let expanded = expand_dash_template(media_tpl, rep_id, num, bandwidth, t);
            let uri = join_url(base_url, &expanded)?;
            segments.push(SegmentRef {
                ordinal: i as u64,
                media_sequence: num,
                discontinuity_epoch: 0,
                uri,
                byte_range: None,
                init: init.clone(),
                start_time: RationalTime::new(t, timescale),
                duration: RationalTime::new(dur, timescale),
                encryption: seg_enc.clone(),
            });
            total_ticks = total_ticks.saturating_add(dur);
        }
    }

    let computed = if total_ticks > 0 {
        Some(RationalTime::new(total_ticks, timescale))
    } else {
        period_duration
    };
    Ok((segments, computed))
}

fn expand_segment_list(
    list: &RawSegmentList,
    base_url: &Url,
    period_duration: Option<RationalTime>,
    seg_enc: &SegmentEncryption,
) -> Result<(Vec<SegmentRef>, Option<RationalTime>), Fault> {
    let timescale = list.timescale.unwrap_or(1).max(1);
    let start_number = list.start_number.unwrap_or(1);
    let init = match &list.initialization {
        Some(raw_init) => {
            let uri = match &raw_init.source_url {
                Some(u) => join_url(base_url, u)?,
                None => base_url.clone(),
            };
            Some(Arc::new(InitSegment {
                uri,
                byte_range: raw_init.range,
                encryption: seg_enc.clone(),
            }))
        }
        None => None,
    };

    let seg_dur = list.duration.unwrap_or(0);
    let mut segments = Vec::with_capacity(list.urls.len().min(MAX_TRACK_SEGMENTS));
    let mut cur_t: u64 = 0;

    for (idx, item) in list.urls.iter().take(MAX_TRACK_SEGMENTS).enumerate() {
        let uri = match &item.media {
            Some(m) => join_url(base_url, m)?,
            None => base_url.clone(),
        };
        let dur_ticks = seg_dur;
        segments.push(SegmentRef {
            ordinal: idx as u64,
            media_sequence: start_number.saturating_add(idx as u64),
            discontinuity_epoch: 0,
            uri,
            byte_range: item.media_range,
            init: init.clone(),
            start_time: RationalTime::new(cur_t, timescale),
            duration: RationalTime::new(dur_ticks, timescale),
            encryption: seg_enc.clone(),
        });
        cur_t = cur_t.saturating_add(dur_ticks);
    }

    let computed = if cur_t > 0 {
        Some(RationalTime::new(cur_t, timescale))
    } else {
        period_duration
    };
    Ok((segments, computed))
}

fn expand_segment_base(
    sb: &RawSegmentBase,
    base_url: &Url,
    period_duration: Option<RationalTime>,
    seg_enc: &SegmentEncryption,
) -> Result<(Vec<SegmentRef>, Option<RationalTime>), Fault> {
    let timescale = sb.timescale.unwrap_or(1).max(1);
    let init = match &sb.initialization {
        Some(raw_init) => {
            let uri = match &raw_init.source_url {
                Some(u) => join_url(base_url, u)?,
                None => base_url.clone(),
            };
            Some(Arc::new(InitSegment {
                uri,
                byte_range: raw_init.range,
                encryption: seg_enc.clone(),
            }))
        }
        None => None,
    };

    let dur = period_duration
        .map(|d| d.rescale(timescale))
        .unwrap_or(RationalTime::new(0, timescale));

    // Single-file on-demand DASH representation: fetch complete file via BaseURL
    // (preserving `init` metadata for inspection/sidx tooling).
    let seg = SegmentRef {
        ordinal: 0,
        media_sequence: 0,
        discontinuity_epoch: 0,
        uri: base_url.clone(),
        byte_range: None,
        init,
        start_time: RationalTime::new(0, timescale),
        duration: dur,
        encryption: seg_enc.clone(),
    };
    Ok((vec![seg], period_duration))
}

/// Expands ISO/IEC 23009-1 DASH template identifiers:
/// `$$`, `$RepresentationID$`, `$Number[%0Nd]$`, `$Time[%0Nd]$`, `$Bandwidth[%0Nd]$`.
pub fn expand_dash_template(
    template: &str,
    rep_id: &str,
    number: u64,
    bandwidth: u64,
    time: u64,
) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let bytes = template.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'$'
            && let Some(rel_end) = template[i + 1..].find('$')
        {
            let token = &template[i + 1..i + 1 + rel_end];
            if token.is_empty() {
                out.push('$');
            } else if token == "RepresentationID" {
                out.push_str(rep_id);
            } else if let Some(fmt_spec) = token.strip_prefix("Number") {
                out.push_str(&format_dash_uint(number, fmt_spec));
            } else if let Some(fmt_spec) = token.strip_prefix("Time") {
                out.push_str(&format_dash_uint(time, fmt_spec));
            } else if let Some(fmt_spec) = token.strip_prefix("Bandwidth") {
                out.push_str(&format_dash_uint(bandwidth, fmt_spec));
            } else {
                out.push('$');
                out.push_str(token);
                out.push('$');
            }
            i += rel_end + 2;
            continue;
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn format_dash_uint(val: u64, fmt_spec: &str) -> String {
    if fmt_spec.is_empty() {
        return val.to_string();
    }
    // Supports standard DASH printf specs like `%05d`, `%04u`, `%08x`, `%08X`
    if let Some(rest) = fmt_spec.strip_prefix('%')
        && !rest.is_empty()
    {
        let kind = rest.as_bytes()[rest.len() - 1];
        let width_part = &rest[..rest.len() - 1];
        let zero_pad = width_part.starts_with('0');
        let width: usize = width_part
            .trim_start_matches('0')
            .parse()
            .unwrap_or(0)
            .min(32);
        return match kind {
            b'd' | b'u' | b'i' => {
                if zero_pad && width > 0 {
                    format!("{val:0width$}")
                } else if width > 0 {
                    format!("{val:width$}")
                } else {
                    val.to_string()
                }
            }
            b'x' => {
                if zero_pad && width > 0 {
                    format!("{val:0width$x}")
                } else {
                    format!("{val:x}")
                }
            }
            b'X' => {
                if zero_pad && width > 0 {
                    format!("{val:0width$X}")
                } else {
                    format!("{val:X}")
                }
            }
            _ => val.to_string(),
        };
    }
    val.to_string()
}

fn detect_dash_drm(attrs: &HashMap<String, String>) -> Option<DrmSystem> {
    let scheme = attrs.get("schemeIdUri").map(String::as_str).unwrap_or("");
    if let Some(sys) = DrmSystem::from_scheme_uri(scheme) {
        return Some(sys);
    }
    if let Some(val) = attrs.get("value") {
        let lower = val.to_ascii_lowercase();
        if lower == "cenc" || lower == "cbcs" || lower == "cens" || lower == "cbc1" {
            return Some(DrmSystem::Cenc);
        }
    }
    None
}

fn select_primary_drm(systems: &[DrmSystem]) -> Option<DrmSystem> {
    // Prefer specific DRM system names over generic CENC when both appear on an AdaptationSet.
    [
        DrmSystem::Widevine,
        DrmSystem::PlayReady,
        DrmSystem::FairPlay,
        DrmSystem::SampleAes,
        DrmSystem::Cenc,
        DrmSystem::Unknown,
    ]
    .into_iter()
    .find(|preferred| systems.contains(preferred))
}

fn is_hdr_property(attrs: &HashMap<String, String>) -> bool {
    let scheme = attrs
        .get("schemeIdUri")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let val = attrs.get("value").map(|s| s.trim()).unwrap_or("");

    // CICP TransferCharacteristics: 16 = SMPTE ST 2084 (PQ), 18 = ARIB STD-B67 (HLG)
    if (scheme.contains("cicp:transfercharacteristics")
        || scheme.contains("transfer-characteristics"))
        && (val == "16" || val == "18")
    {
        return true;
    }
    false
}

fn infer_dash_role(
    content_type: Option<&str>,
    mime_type: Option<&str>,
    codecs: Option<&str>,
    width: Option<u32>,
    height: Option<u32>,
) -> TrackRole {
    if let Some(ct) = content_type {
        let l = ct.to_ascii_lowercase();
        if l.starts_with("video") {
            return TrackRole::Video;
        }
        if l.starts_with("audio") {
            return TrackRole::Audio;
        }
        if l.starts_with("text") || l.contains("subtitle") {
            return TrackRole::Subtitle;
        }
    }
    if let Some(m) = mime_type {
        let l = m.to_ascii_lowercase();
        if l.starts_with("video/") {
            return TrackRole::Video;
        }
        if l.starts_with("audio/") {
            return TrackRole::Audio;
        }
        if l.starts_with("text/") || l.contains("ttml") || l.contains("vtt") {
            return TrackRole::Subtitle;
        }
    }
    if width.is_some() || height.is_some() {
        return TrackRole::Video;
    }
    if let Some(c) = codecs {
        let l = c.to_ascii_lowercase();
        if l.starts_with("mp4a")
            || l.starts_with("opus")
            || l.starts_with("ac-3")
            || l.starts_with("ec-3")
            || l.starts_with("vorbis")
        {
            return TrackRole::Audio;
        }
        if l.starts_with("wvtt") || l.starts_with("stpp") {
            return TrackRole::Subtitle;
        }
    }
    TrackRole::Video
}

fn infer_dash_container(
    mime_type: Option<&str>,
    codecs: Option<&str>,
    role: TrackRole,
) -> SegmentContainer {
    if role == TrackRole::Subtitle {
        return SegmentContainer::WebVtt;
    }
    if let Some(m) = mime_type {
        let l = m.to_ascii_lowercase();
        if l.contains("webm") {
            return SegmentContainer::Webm;
        }
        if l.contains("mp2t") {
            return SegmentContainer::MpegTs;
        }
        if l.contains("mp4") {
            return SegmentContainer::Fmp4;
        }
    }
    if let Some(c) = codecs {
        let l = c.to_ascii_lowercase();
        if l.starts_with("vp8") || l.starts_with("vp9") || l.starts_with("vp09") || l == "opus" {
            return SegmentContainer::Webm;
        }
    }
    SegmentContainer::Fmp4
}

fn merge_opt_template(
    period: Option<&RawSegmentTemplate>,
    as_tpl: Option<&RawSegmentTemplate>,
    rep_tpl: Option<&RawSegmentTemplate>,
) -> Option<RawSegmentTemplate> {
    if period.is_none() && as_tpl.is_none() && rep_tpl.is_none() {
        return None;
    }
    let mut merged = RawSegmentTemplate::default();
    if let Some(p) = period {
        merged.merge_from(p);
    }
    if let Some(a) = as_tpl {
        merged.merge_from(a);
    }
    if let Some(r) = rep_tpl {
        merged.merge_from(r);
    }
    Some(merged)
}

fn merge_opt_list(
    period: Option<&RawSegmentList>,
    as_list: Option<&RawSegmentList>,
    rep_list: Option<&RawSegmentList>,
) -> Option<RawSegmentList> {
    if period.is_none() && as_list.is_none() && rep_list.is_none() {
        return None;
    }
    let mut merged = RawSegmentList::default();
    if let Some(p) = period {
        merged.merge_from(p);
    }
    if let Some(a) = as_list {
        merged.merge_from(a);
    }
    if let Some(r) = rep_list {
        merged.merge_from(r);
    }
    Some(merged)
}

fn merge_opt_base(
    period: Option<&RawSegmentBase>,
    as_base: Option<&RawSegmentBase>,
    rep_base: Option<&RawSegmentBase>,
) -> Option<RawSegmentBase> {
    if period.is_none() && as_base.is_none() && rep_base.is_none() {
        return None;
    }
    let mut merged = RawSegmentBase::default();
    if let Some(p) = period {
        merged.merge_from(p);
    }
    if let Some(a) = as_base {
        merged.merge_from(a);
    }
    if let Some(r) = rep_base {
        merged.merge_from(r);
    }
    Some(merged)
}

fn resolve_base_urls(parent: &Url, base_urls: &[String]) -> Result<Url, Fault> {
    if let Some(first) = base_urls.first() {
        join_url(parent, first)
    } else {
        Ok(parent.clone())
    }
}

fn join_url(base: &Url, relative: &str) -> Result<Url, Fault> {
    base.join(relative.trim()).map_err(|e| {
        Fault::new(
            "INVALID_MANIFEST",
            format!("Failed to resolve DASH URL '{relative}': {e}"),
            false,
        )
    })
}

fn local_name(full: &[u8]) -> String {
    let raw = std::str::from_utf8(full).unwrap_or("");
    match raw.rsplit_once(':') {
        Some((_, local)) => local.to_string(),
        None => raw.to_string(),
    }
}

fn extract_attrs(e: &BytesStart<'_>) -> Result<HashMap<String, String>, Fault> {
    let mut map = HashMap::new();
    for attr_res in e.attributes() {
        let attr = attr_res.map_err(|err| {
            Fault::new(
                "INVALID_MANIFEST",
                format!("Invalid XML attribute in DASH MPD: {err}"),
                false,
            )
        })?;
        let key = local_name(attr.key.as_ref());
        let val = attr
            .unescape_value()
            .map_err(|err| {
                Fault::new(
                    "INVALID_MANIFEST",
                    format!("Invalid XML attribute value in DASH MPD: {err}"),
                    false,
                )
            })?
            .into_owned();
        map.insert(key, val);
    }
    Ok(map)
}

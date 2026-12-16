use crate::{Result, error};
pub use pdm_ipc::{
    AudioTrack, DeliveryPlan, MediaIdentity, MediaMetadata, MediaPlan, MediaPlanSummary,
    MediaVariant, ResolvedSource, SubtitleTrack, TrackRequestSpec, WireHeaders,
};

pub fn quality(height: Option<u32>, fps: Option<u32>, hdr: bool) -> String {
    let mut label = match height {
        Some(2160) => "4K".into(),
        Some(h) => format!("{h}P"),
        None => "Video".into(),
    };
    if let Some(f) = fps.filter(|&f| f >= 50) {
        label.push_str(&f.to_string());
    }
    if hdr {
        label.push_str(" HDR");
    }
    label
}
pub fn select(
    plan: &MediaPlan,
    url: &str,
    id: &str,
    audio: Option<&str>,
) -> Result<ResolvedSource> {
    let v = plan
        .summary
        .variants
        .iter()
        .find(|v| v.id == id)
        .ok_or_else(|| error("NO_USABLE_FORMATS"))?;
    let mut ids = vec![v.id.clone()];
    let mut selector = v.format_selector.clone();
    let mut delivery = v.delivery_plan;
    let track = if let Some(a) = audio.or_else(|| v.audio_ids.first().map(String::as_str)) {
        if !v.audio_ids.iter().any(|i| i == a) {
            return Err(error("NO_USABLE_FORMATS"));
        }
        ids.push(a.to_owned());
        selector = format!("{id}+{a}");
        let track = plan.requests.get(a).cloned();
        if track.is_none() {
            delivery = DeliveryPlan::ExternalDownloader;
        }
        track
    } else {
        None
    };
    Ok(ResolvedSource {
        original_headers: None,
        original_url: url.into(),
        media_identity: plan.summary.identity.clone(),
        thumbnail_id: plan.summary.metadata.thumbnail_id.clone(),
        quality_label: v.quality_label.clone(),
        provider_format_ids: ids,
        delivery_plan: delivery,
        format_selector: selector,
        video: plan.requests.get(id).cloned().unwrap_or_default(),
        audio: track,
        fragments: if delivery == DeliveryPlan::OrderedFragments {
            plan.fragments.clone()
        } else {
            Vec::new()
        },
        profile_id: None,
    })
}

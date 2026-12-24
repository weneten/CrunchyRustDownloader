use base64::Engine;
use clap::ValueEnum;
use roxmltree::{Document, Node};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    error::{CrdlError, Result},
    util::parse_iso8601_duration,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    Auto,
    #[serde(alias = "h264")]
    #[value(alias = "h264")]
    Avc,
    #[serde(alias = "h265")]
    #[value(alias = "h265")]
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::Auto => "auto",
            VideoCodec::Avc => "avc",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
        }
    }

    pub fn next(self) -> Self {
        match self {
            VideoCodec::Auto => VideoCodec::Avc,
            VideoCodec::Avc => VideoCodec::Hevc,
            VideoCodec::Hevc => VideoCodec::Av1,
            VideoCodec::Av1 => VideoCodec::Auto,
        }
    }

    pub fn matches_codecs(self, codecs: Option<&str>) -> bool {
        if self == VideoCodec::Auto {
            return true;
        }
        let Some(raw) = codecs else {
            return false;
        };
        raw.split(',').any(|part| {
            let tok = part.trim().to_ascii_lowercase();
            match self {
                VideoCodec::Auto => true,
                VideoCodec::Avc => {
                    tok.starts_with("avc1") || tok.starts_with("avc3") || tok.starts_with("h264")
                }
                VideoCodec::Hevc => {
                    tok.starts_with("hvc1")
                        || tok.starts_with("hev1")
                        || tok.starts_with("hevc")
                        || tok.starts_with("h265")
                }
                VideoCodec::Av1 => tok.starts_with("av01") || tok.starts_with("av1"),
            }
        })
    }
}

pub const WIDEVINE_SYSTEM_ID: [u8; 16] = [
    0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21, 0xed,
];
pub const PLAYREADY_SYSTEM_ID: [u8; 16] = [
    0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88, 0x5f, 0x95,
];
pub const WIDEVINE_SCHEME_SUFFIX: &str = "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub url: String,
    /// Inclusive byte range `(start, end)`.
    pub range: Option<(u64, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackSource {
    Segmented {
        init: Segment,
        segments: Vec<Segment>,
    },
    SingleFile {
        url: String,
    },
}

fn normalize_url_for_fingerprint(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw) {
        parsed.path().to_string()
    } else {
        raw.split(['?', '#']).next().unwrap_or(raw).to_string()
    }
}

impl TrackSource {
    pub fn fingerprint_material(&self) -> String {
        match self {
            TrackSource::Segmented { init, segments } => {
                let mut s = format!(
                    "S|{}|{:?}",
                    normalize_url_for_fingerprint(&init.url),
                    init.range
                );
                for seg in segments {
                    s.push_str(&format!(
                        "|{}|{:?}",
                        normalize_url_for_fingerprint(&seg.url),
                        seg.range
                    ));
                }
                s
            }
            TrackSource::SingleFile { url } => {
                format!("F|{}", normalize_url_for_fingerprint(url))
            }
        }
    }

    /// Returns a compact 64-character hex SHA-256 digest of the track identity
    /// and normalized segment paths/ranges so CDN host/token rotation does not
    /// invalidate resume state and `state.json` stays tiny.
    pub fn stable_fingerprint(&self, representation_id: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(representation_id.as_bytes());
        hasher.update(b"\0");
        match self {
            TrackSource::Segmented { init, segments } => {
                hasher.update(b"S\0");
                hasher.update((segments.len() as u64).to_be_bytes());
                hasher.update(b"\0");
                hasher.update(normalize_url_for_fingerprint(&init.url).as_bytes());
                hasher.update(b"\0");
                if let Some((start, end)) = init.range {
                    hasher.update(b"R");
                    hasher.update(start.to_be_bytes());
                    hasher.update(end.to_be_bytes());
                } else {
                    hasher.update(b"N");
                }
                for seg in segments {
                    hasher.update(b"\0");
                    hasher.update(normalize_url_for_fingerprint(&seg.url).as_bytes());
                    hasher.update(b"\0");
                    if let Some((start, end)) = seg.range {
                        hasher.update(b"R");
                        hasher.update(start.to_be_bytes());
                        hasher.update(end.to_be_bytes());
                    } else {
                        hasher.update(b"N");
                    }
                }
            }
            TrackSource::SingleFile { url } => {
                hasher.update(b"F\0");
                hasher.update(0u64.to_be_bytes());
                hasher.update(b"\0");
                hasher.update(normalize_url_for_fingerprint(url).as_bytes());
            }
        }
        hex::encode(hasher.finalize())
    }
}

#[derive(Debug, Clone)]
pub struct SelectedTrack {
    pub representation_id: String,
    pub label: String,
    pub bandwidth: u64,
    pub height: Option<u64>,
    pub source: TrackSource,
}

#[derive(Debug, Clone)]
pub struct SelectedTracks {
    pub video: SelectedTrack,
    pub audio: SelectedTrack,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentProtection {
    pub scheme_id_uri: Option<String>,
    pub pssh: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TimelineEntry {
    pub t: Option<u64>,
    pub d: u64,
    pub r: i64,
}

#[derive(Debug, Clone, Default)]
pub struct SegmentTemplate {
    pub media: Option<String>,
    pub initialization: Option<String>,
    pub start_number: Option<u64>,
    pub timescale: Option<u64>,
    pub duration: Option<u64>,
    pub timeline: Option<Vec<TimelineEntry>>,
}

impl SegmentTemplate {
    fn overlay(&self, parent: Option<&SegmentTemplate>) -> SegmentTemplate {
        let base = parent.cloned().unwrap_or_default();
        SegmentTemplate {
            media: self.media.clone().or(base.media),
            initialization: self.initialization.clone().or(base.initialization),
            start_number: self.start_number.or(base.start_number),
            timescale: self.timescale.or(base.timescale),
            duration: self.duration.or(base.duration),
            timeline: self.timeline.clone().or(base.timeline),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SegmentBase {
    pub index_range: Option<String>,
    pub init_range: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Representation {
    pub id: String,
    pub bandwidth: u64,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub codecs: Option<String>,
    pub mime_type: Option<String>,
    pub base_url: Option<String>,
    pub content_protections: Vec<ContentProtection>,
    pub segment_template: Option<SegmentTemplate>,
    pub segment_base: Option<SegmentBase>,
}

#[derive(Debug, Clone)]
pub struct AdaptationSet {
    pub content_type: Option<String>,
    pub mime_type: Option<String>,
    pub lang: Option<String>,
    pub roles: Vec<String>,
    pub base_url: Option<String>,
    pub content_protections: Vec<ContentProtection>,
    pub segment_template: Option<SegmentTemplate>,
    pub segment_base: Option<SegmentBase>,
    pub representations: Vec<Representation>,
}

#[derive(Debug, Clone)]
pub struct Period {
    pub id: Option<String>,
    pub duration: Option<f64>,
    pub base_url: Option<String>,
    pub content_protections: Vec<ContentProtection>,
    pub adaptation_sets: Vec<AdaptationSet>,
}

#[derive(Debug, Clone)]
pub struct Mpd {
    pub manifest_url: String,
    pub base_url: Option<String>,
    pub content_protections: Vec<ContentProtection>,
    pub periods: Vec<Period>,
}

impl Mpd {
    pub fn parse(xml: &str, manifest_url: &str) -> Result<Self> {
        let doc = Document::parse(xml.trim_start_matches('\u{feff}'))
            .map_err(|e| CrdlError::Download(format!("MPD is not valid XML: {e}")))?;
        let root = doc.root_element();
        if root.tag_name().name() != "MPD" {
            return Err(CrdlError::Download(format!(
                "Manifest is not an MPD (root element: {})",
                root.tag_name().name()
            )));
        }
        let base_url = child_text(root, "BaseURL");
        let content_protections = parse_protections(root);
        let mut periods = Vec::new();
        for period_node in children(root, "Period") {
            let duration = period_node
                .attribute("duration")
                .and_then(parse_iso8601_duration);
            let mut adaptation_sets = Vec::new();
            for set_node in children(period_node, "AdaptationSet") {
                let period_template =
                    child(period_node, "SegmentTemplate").map(parse_segment_template);
                let segment_template = child(set_node, "SegmentTemplate")
                    .map(parse_segment_template)
                    .or_else(|| period_template.clone());
                let segment_base = child(set_node, "SegmentBase").map(parse_segment_base);
                let mut reps = Vec::new();
                for rep_node in children(set_node, "Representation") {
                    let rep_template =
                        child(rep_node, "SegmentTemplate").map(parse_segment_template);
                    let effective_template = match rep_template {
                        Some(rep) => Some(rep.overlay(segment_template.as_ref())),
                        None => segment_template.clone(),
                    };
                    let rep_base = child(rep_node, "SegmentBase").map(parse_segment_base);
                    let effective_base = rep_base.or_else(|| segment_base.clone());
                    reps.push(Representation {
                        id: rep_node.attribute("id").unwrap_or("").to_string(),
                        bandwidth: rep_node
                            .attribute("bandwidth")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0),
                        width: rep_node.attribute("width").and_then(|v| v.parse().ok()),
                        height: rep_node.attribute("height").and_then(|v| v.parse().ok()),
                        codecs: rep_node
                            .attribute("codecs")
                            .or_else(|| set_node.attribute("codecs"))
                            .map(ToOwned::to_owned),
                        mime_type: rep_node.attribute("mimeType").map(ToOwned::to_owned),
                        base_url: child_text(rep_node, "BaseURL"),
                        content_protections: parse_protections(rep_node),
                        segment_template: effective_template,
                        segment_base: effective_base,
                    });
                }
                adaptation_sets.push(AdaptationSet {
                    content_type: set_node.attribute("contentType").map(ToOwned::to_owned),
                    mime_type: set_node.attribute("mimeType").map(ToOwned::to_owned),
                    lang: set_node.attribute("lang").map(ToOwned::to_owned),
                    roles: children(set_node, "Role")
                        .filter_map(|n| n.attribute("value").map(ToOwned::to_owned))
                        .collect(),
                    base_url: child_text(set_node, "BaseURL"),
                    content_protections: parse_protections(set_node),
                    segment_template,
                    segment_base,
                    representations: reps,
                });
            }
            periods.push(Period {
                id: period_node.attribute("id").map(ToOwned::to_owned),
                duration,
                base_url: child_text(period_node, "BaseURL"),
                content_protections: parse_protections(period_node),
                adaptation_sets,
            });
        }
        if periods.is_empty() {
            return Err(CrdlError::Download("MPD contains no Period".into()));
        }
        Ok(Self {
            manifest_url: manifest_url.to_string(),
            base_url,
            content_protections,
            periods,
        })
    }

    fn period_base(&self, period: &Period) -> Result<Url> {
        let manifest = Url::parse(&self.manifest_url)
            .map_err(|e| CrdlError::Download(format!("invalid manifest URL: {e}")))?;
        let root = join_base(&manifest, self.base_url.as_deref())?;
        join_base(&root, period.base_url.as_deref())
    }

    fn set_base(&self, period: &Period, set: &AdaptationSet) -> Result<Url> {
        let base = self.period_base(period)?;
        join_base(&base, set.base_url.as_deref())
    }

    fn rep_base(&self, period: &Period, set: &AdaptationSet, rep: &Representation) -> Result<Url> {
        let base = self.set_base(period, set)?;
        join_base(&base, rep.base_url.as_deref())
    }

    /// Collects all ContentProtection elements and returns the Widevine PSSH
    /// payload (WidevinePsshData protobuf, without the PSSH box header). A box
    /// labeled PlayReady/Common that carries a Widevine payload is tolerated.
    pub fn widevine_pssh_payload(&self) -> Option<Vec<u8>> {
        let mut candidates: Vec<&ContentProtection> = Vec::new();
        candidates.extend(self.content_protections.iter());
        for period in &self.periods {
            candidates.extend(period.content_protections.iter());
            for set in &period.adaptation_sets {
                candidates.extend(set.content_protections.iter());
                for rep in &set.representations {
                    candidates.extend(rep.content_protections.iter());
                }
            }
        }
        // Entries explicitly declared as Widevine first.
        candidates.sort_by_key(|cp| {
            let explicit = cp
                .scheme_id_uri
                .as_deref()
                .map(|s| s.to_ascii_lowercase().contains(WIDEVINE_SCHEME_SUFFIX))
                .unwrap_or(false);
            if explicit {
                0
            } else {
                1
            }
        });
        for cp in candidates {
            if let Some(pssh) = cp.pssh.as_deref() {
                if let Some(payload) = extract_pssh_payload_from_base64(pssh) {
                    return Some(payload);
                }
            }
        }
        // Fallback: some MPDs carry the PSSH in ContentProtection without a text
        // node but as Base64 in the `value` attribute (already handled in parsing).
        None
    }

    fn candidates(&self, want_video: bool) -> Result<(&Period, Vec<(usize, usize)>)> {
        if self.periods.is_empty() {
            return Err(CrdlError::Download("MPD contains no Period".into()));
        }
        let mut chosen: Option<(&Period, Vec<(usize, usize)>)> = None;
        for period in &self.periods {
            let cands = period_candidates(period, want_video);
            if cands.is_empty() {
                continue;
            }
            let replace = match &chosen {
                None => true,
                Some((best, _)) => match (period.duration, best.duration) {
                    (Some(cur), Some(prev)) => cur > prev,
                    (Some(_), None) => true,
                    _ => false,
                },
            };
            if replace {
                chosen = Some((period, cands));
            }
        }
        match chosen {
            Some(pair) => Ok(pair),
            None => Ok((&self.periods[0], Vec::new())),
        }
    }

    /// Selects only the video representation with an optional preferred codec
    /// (falling back to all video candidates if the requested codec is absent).
    pub fn select_video_track_with_codec(
        &self,
        video_quality: &str,
        codec: VideoCodec,
    ) -> Result<SelectedTrack> {
        let (period, candidates) = self.candidates(true)?;
        let filtered: Vec<(usize, usize)> = if codec == VideoCodec::Auto {
            Vec::new()
        } else {
            candidates
                .iter()
                .copied()
                .filter(|&(s, r)| {
                    codec.matches_codecs(
                        period.adaptation_sets[s].representations[r]
                            .codecs
                            .as_deref(),
                    )
                })
                .collect()
        };
        let effective = if filtered.is_empty() {
            &candidates
        } else {
            &filtered
        };
        let (set_idx, rep_idx) = select_video_candidate(period, effective, video_quality)?;
        self.build_track(period, set_idx, rep_idx)
    }

    /// Selects only the video representation (useful when a manifest is used
    /// for the video download only).
    pub fn select_video_track(&self, video_quality: &str) -> Result<SelectedTrack> {
        self.select_video_track_with_codec(video_quality, VideoCodec::Auto)
    }

    /// Selects only the audio representation.
    pub fn select_audio_track(&self, audio_quality: &str) -> Result<SelectedTrack> {
        let (period, candidates) = self.candidates(false)?;
        let (set_idx, rep_idx) = select_audio_candidate(period, &candidates, audio_quality)?;
        self.build_track(period, set_idx, rep_idx)
    }

    /// Selects the video and audio representation matching the quality and
    /// builds the segment URLs from the primary content Period.
    pub fn select_tracks(
        &self,
        video_quality: &str,
        audio_quality: &str,
    ) -> Result<SelectedTracks> {
        let video = self.select_video_track(video_quality)?;
        let audio = self.select_audio_track(audio_quality)?;
        Ok(SelectedTracks { video, audio })
    }

    fn build_track(
        &self,
        period: &Period,
        set_idx: usize,
        rep_idx: usize,
    ) -> Result<SelectedTrack> {
        let set = period
            .adaptation_sets
            .get(set_idx)
            .ok_or_else(|| CrdlError::Download("AdaptationSet missing".into()))?;
        let rep = set
            .representations
            .get(rep_idx)
            .ok_or_else(|| CrdlError::Download("Representation missing".into()))?;
        let base = self.rep_base(period, set, rep)?;
        let template = rep
            .segment_template
            .as_ref()
            .or(set.segment_template.as_ref());
        let source = if let Some(template) = template {
            if template.media.is_some() {
                self.build_segmented(period, rep, template, &base)?
            } else {
                TrackSource::SingleFile {
                    url: base.to_string(),
                }
            }
        } else {
            TrackSource::SingleFile {
                url: base.to_string(),
            }
        };
        let height = rep.height;
        let label = if let Some(h) = height {
            format!("{h}p")
        } else if rep.bandwidth > 0 {
            format!("{}k", (rep.bandwidth + 500) / 1000)
        } else {
            rep.id.clone()
        };
        Ok(SelectedTrack {
            representation_id: rep.id.clone(),
            label,
            bandwidth: rep.bandwidth,
            height,
            source,
        })
    }

    fn build_segmented(
        &self,
        period: &Period,
        rep: &Representation,
        template: &SegmentTemplate,
        base: &Url,
    ) -> Result<TrackSource> {
        let rep_id = rep.id.as_str();
        let bandwidth = rep.bandwidth;
        let start_number = template.start_number.unwrap_or(1);
        let timescale = template.timescale.unwrap_or(1).max(1);
        let init_tpl = template.initialization.as_deref().ok_or_else(|| {
            CrdlError::Download(format!(
                "SegmentTemplate for Representation {} has no Initialization",
                rep.id
            ))
        })?;
        let init_expanded = expand_template(init_tpl, rep_id, bandwidth, start_number, 0)?;
        let init_url = resolve_url(base, &init_expanded)?;
        let media_tpl = template.media.as_deref().ok_or_else(|| {
            CrdlError::Download(format!(
                "SegmentTemplate for Representation {} has no media template",
                rep.id
            ))
        })?;
        let mut segments = Vec::new();
        if let Some(timeline) = &template.timeline {
            let mut current_time: u64 = 0;
            let mut number = start_number;
            for (idx, entry) in timeline.iter().enumerate() {
                let t = entry.t.unwrap_or(current_time);
                if entry.d == 0 {
                    return Err(CrdlError::Download(format!(
                        "SegmentTimeline for {} contains S@d=0",
                        rep.id
                    )));
                }
                let count: u64 = if entry.r >= 0 {
                    (entry.r as u64).saturating_add(1)
                } else {
                    // r == -1: until the next S@t or the end of the period.
                    if let Some(next_t) = timeline.get(idx + 1).and_then(|s| s.t) {
                        if next_t <= t {
                            1
                        } else {
                            (next_t - t).div_ceil(entry.d)
                        }
                    } else if let Some(duration) = period.duration {
                        let end = (duration.max(0.0) * timescale as f64).ceil() as u64;
                        if end > t {
                            (end - t).div_ceil(entry.d)
                        } else {
                            1
                        }
                    } else {
                        return Err(CrdlError::Download(format!(
                            "SegmentTimeline for {} uses r=-1 without a next timestamp or period duration",
                            rep.id
                        )));
                    }
                };
                for i in 0..count {
                    let seg_time = t.saturating_add(i.saturating_mul(entry.d));
                    let seg_number = number.saturating_add(i);
                    let expanded =
                        expand_template(media_tpl, rep_id, bandwidth, seg_number, seg_time)?;
                    segments.push(Segment {
                        url: resolve_url(base, &expanded)?,
                        range: None,
                    });
                }
                number = number.saturating_add(count);
                current_time = t.saturating_add(count.saturating_mul(entry.d));
            }
        } else if let Some(duration) = template.duration {
            if duration == 0 {
                return Err(CrdlError::Download(format!(
                    "SegmentTemplate for {} has duration=0",
                    rep.id
                )));
            }
            let period_duration = period.duration.ok_or_else(|| {
                CrdlError::Download(format!(
                    "SegmentTemplate for {} uses duration, but the Period has no duration",
                    rep.id
                ))
            })?;
            let count = ((period_duration * timescale as f64) / duration as f64).ceil() as u64;
            let count = count.max(1);
            for i in 0..count {
                let number = start_number.saturating_add(i);
                let time = i.saturating_mul(duration);
                let expanded = expand_template(media_tpl, rep_id, bandwidth, number, time)?;
                segments.push(Segment {
                    url: resolve_url(base, &expanded)?,
                    range: None,
                });
            }
        } else {
            return Err(CrdlError::Download(format!(
                "SegmentTemplate for {} has neither SegmentTimeline nor duration",
                rep.id
            )));
        }
        if segments.is_empty() {
            return Err(CrdlError::Download(format!(
                "SegmentTemplate for {} produced no segments",
                rep.id
            )));
        }
        Ok(TrackSource::Segmented {
            init: Segment {
                url: init_url,
                range: None,
            },
            segments,
        })
    }
}

fn period_candidates(period: &Period, want_video: bool) -> Vec<(usize, usize)> {
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    for (set_idx, set) in period.adaptation_sets.iter().enumerate() {
        if set.representations.is_empty() {
            continue;
        }
        let is_video = set
            .content_type
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case("video"))
            .unwrap_or(false)
            || set
                .mime_type
                .as_deref()
                .map(|s| s.to_ascii_lowercase().starts_with("video/"))
                .unwrap_or(false)
            || set.representations.iter().any(|r| r.height.is_some());
        let is_audio = !is_video
            && (set
                .content_type
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("audio"))
                .unwrap_or(false)
                || set
                    .mime_type
                    .as_deref()
                    .map(|s| s.to_ascii_lowercase().starts_with("audio/"))
                    .unwrap_or(false)
                || set.representations.iter().all(|r| r.height.is_none()));
        if (want_video && is_video) || (!want_video && is_audio) {
            candidates.extend((0..set.representations.len()).map(|i| (set_idx, i)));
        }
    }
    candidates
}

fn select_video_candidate(
    period: &Period,
    candidates: &[(usize, usize)],
    quality: &str,
) -> Result<(usize, usize)> {
    if candidates.is_empty() {
        return Err(CrdlError::Download(
            "MPD contains no video Representation".into(),
        ));
    }
    let rep = |(s, r): (usize, usize)| &period.adaptation_sets[s].representations[r];
    let q = quality.trim().to_ascii_lowercase();
    if q == "best" || q == "max" || q == "highest" {
        let mut sorted: Vec<(usize, usize)> = candidates.to_vec();
        sorted.sort_by_key(|&c| (rep(c).height.unwrap_or(0), rep(c).bandwidth));
        return Ok(*sorted.last().unwrap());
    }
    if q == "worst" || q == "min" || q == "lowest" {
        let mut sorted: Vec<(usize, usize)> = candidates.to_vec();
        sorted.sort_by_key(|&c| (rep(c).height.unwrap_or(0), rep(c).bandwidth));
        return Ok(sorted[0]);
    }
    let target = parse_video_quality(&q)?;
    let with_height: Vec<(usize, usize)> = candidates
        .iter()
        .copied()
        .filter(|&c| rep(c).height.is_some())
        .collect();
    if with_height.is_empty() {
        return Ok(candidates[0]);
    }
    // Prefer the exact height, else the largest height <= target, else the smallest.
    if let Some(&c) = with_height
        .iter()
        .filter(|&&c| rep(c).height == Some(target))
        .max_by_key(|&&c| rep(c).bandwidth)
    {
        return Ok(c);
    }
    if let Some(&c) = with_height
        .iter()
        .filter(|&&c| rep(c).height.unwrap_or(0) <= target)
        .max_by_key(|&&c| (rep(c).height.unwrap_or(0), rep(c).bandwidth))
    {
        return Ok(c);
    }
    let min_height = with_height
        .iter()
        .map(|&c| rep(c).height.unwrap_or(u64::MAX))
        .min()
        .unwrap_or(0);
    let best = with_height
        .iter()
        .copied()
        .filter(|&c| rep(c).height == Some(min_height))
        .max_by_key(|&c| rep(c).bandwidth)
        .unwrap();
    Ok(best)
}

fn select_audio_candidate(
    period: &Period,
    candidates: &[(usize, usize)],
    quality: &str,
) -> Result<(usize, usize)> {
    if candidates.is_empty() {
        return Err(CrdlError::Download(
            "MPD contains no audio Representation".into(),
        ));
    }
    let rep = |(s, r): (usize, usize)| &period.adaptation_sets[s].representations[r];
    let q = quality.trim().to_ascii_lowercase();
    if q == "best" || q == "max" || q == "highest" {
        return Ok(*candidates
            .iter()
            .max_by_key(|&&c| rep(c).bandwidth)
            .unwrap());
    }
    if q == "worst" || q == "min" || q == "lowest" {
        return Ok(*candidates
            .iter()
            .min_by_key(|&&c| rep(c).bandwidth)
            .unwrap());
    }
    let target = parse_audio_quality(&q)?;
    // Prefers the smallest bandwidth >= target (Crunchyroll uses e.g. 192002).
    if let Some(&c) = candidates
        .iter()
        .filter(|&&c| rep(c).bandwidth >= target)
        .min_by_key(|&&c| rep(c).bandwidth)
    {
        return Ok(c);
    }
    Ok(*candidates
        .iter()
        .max_by_key(|&&c| rep(c).bandwidth)
        .unwrap())
}

fn parse_video_quality(q: &str) -> Result<u64> {
    let stripped = q.trim_end_matches(['p', 'i']);
    stripped.parse::<u64>().map_err(|_| {
        CrdlError::InvalidInput(format!(
            "invalid video quality: {q} (e.g. 1080p, best, worst)"
        ))
    })
}

fn parse_audio_quality(q: &str) -> Result<u64> {
    let numeric: String = q.chars().take_while(|c| c.is_ascii_digit()).collect();
    if numeric.is_empty() {
        return Err(CrdlError::InvalidInput(format!(
            "invalid audio quality: {q} (e.g. 192k, best, worst)"
        )));
    }
    let value: u64 = numeric
        .parse()
        .map_err(|_| CrdlError::InvalidInput(format!("invalid audio quality: {q}")))?;
    let is_kbps = q.ends_with('k') || q.contains("kbps") || value < 10_000;
    Ok(if is_kbps { value * 1000 } else { value })
}

fn children<'a, 'input>(
    node: Node<'a, 'input>,
    name: &str,
) -> std::vec::IntoIter<Node<'a, 'input>> {
    let name = name.to_string();
    node.children()
        .filter(move |n| n.is_element() && n.tag_name().name() == name)
        .collect::<Vec<_>>()
        .into_iter()
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    children(node, name).next()
}

fn child_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    child(node, name)
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_protections(node: Node<'_, '_>) -> Vec<ContentProtection> {
    let mut out = Vec::new();
    for cp in children(node, "ContentProtection") {
        let scheme = cp.attribute("schemeIdUri").map(ToOwned::to_owned);
        let pssh = child(cp, "pssh")
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                cp.attribute("pssh")
                    .or_else(|| cp.attribute("cenc:pssh"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .or_else(|| {
                // Some manifests provide the PSSH in the `value` attribute.
                cp.attribute("value")
                    .map(str::trim)
                    .filter(|v| v.len() > 40 && !v.contains('-'))
                    .map(ToOwned::to_owned)
            });
        out.push(ContentProtection {
            scheme_id_uri: scheme,
            pssh,
        });
    }
    out
}

fn parse_segment_template(node: Node<'_, '_>) -> SegmentTemplate {
    let timeline = child(node, "SegmentTimeline").map(|tl| {
        children(tl, "S")
            .map(|s| TimelineEntry {
                t: s.attribute("t").and_then(|v| v.parse().ok()),
                d: s.attribute("d").and_then(|v| v.parse().ok()).unwrap_or(0),
                r: s.attribute("r").and_then(|v| v.parse().ok()).unwrap_or(0),
            })
            .collect()
    });
    SegmentTemplate {
        media: node.attribute("media").map(ToOwned::to_owned),
        initialization: node.attribute("initialization").map(ToOwned::to_owned),
        start_number: node.attribute("startNumber").and_then(|v| v.parse().ok()),
        timescale: node.attribute("timescale").and_then(|v| v.parse().ok()),
        duration: node.attribute("duration").and_then(|v| v.parse().ok()),
        timeline,
    }
}

fn parse_segment_base(node: Node<'_, '_>) -> SegmentBase {
    SegmentBase {
        index_range: node.attribute("indexRange").map(ToOwned::to_owned),
        init_range: child(node, "Initialization")
            .and_then(|i| i.attribute("range"))
            .map(ToOwned::to_owned),
    }
}

fn join_base(base: &Url, child: Option<&str>) -> Result<Url> {
    match child.map(str::trim).filter(|s| !s.is_empty()) {
        Some(child) => base
            .join(child)
            .map_err(|e| CrdlError::Download(format!("invalid BaseURL {child}: {e}"))),
        None => Ok(base.clone()),
    }
}

fn resolve_url(base: &Url, reference: &str) -> Result<String> {
    Ok(base
        .join(reference)
        .map_err(|e| CrdlError::Download(format!("invalid segment URL {reference}: {e}")))?
        .to_string())
}

fn format_template_number(value: u64, width: usize) -> String {
    if width == 0 {
        value.to_string()
    } else {
        format!("{value:0width$}")
    }
}

/// Replaces DASH template placeholders including format specs like `$Number%05d$`.
pub fn expand_template(
    template: &str,
    representation_id: &str,
    bandwidth: u64,
    number: u64,
    time: u64,
) -> Result<String> {
    let mut out = String::with_capacity(template.len() + 16);
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            let ch = template[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            out.push('$');
            i += 2;
            continue;
        }
        let Some(rel_end) = template[i + 1..].find('$') else {
            return Err(CrdlError::Download(format!(
                "SegmentTemplate contains an unterminated placeholder: {template}"
            )));
        };
        let end = i + 1 + rel_end;
        let token = &template[i + 1..end];
        let (name, format) = match token.split_once('%') {
            Some((n, f)) => (n, Some(f)),
            None => (token, None),
        };
        let width = match format {
            None => 0,
            Some(fmt) => {
                let fmt = fmt.trim_end_matches('d');
                if fmt.is_empty() {
                    0
                } else {
                    fmt.parse::<usize>().map_err(|_| {
                        CrdlError::Download(format!("invalid format in SegmentTemplate: ${token}$"))
                    })?
                }
            }
        };
        let replacement = match name {
            "RepresentationID" => representation_id.to_string(),
            "Bandwidth" => format_template_number(bandwidth, width),
            "Number" => format_template_number(number, width),
            "Time" => format_template_number(time, width),
            other => {
                return Err(CrdlError::Download(format!(
                    "unknown SegmentTemplate placeholder: ${other}$"
                )))
            }
        };
        out.push_str(&replacement);
        i = end + 1;
    }
    Ok(out)
}

/// Extracts the PSSH payload from a Base64-encoded PSSH field of the MPD.
/// The box is parsed by its size/`pssh` marker; the system ID may differ
/// from Widevine (Crunchyroll sometimes labels the Widevine PSSH as
/// PlayReady/Common), the payload stays unchanged.
pub fn extract_pssh_payload_from_base64(encoded: &str) -> Option<Vec<u8>> {
    let cleaned: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .ok()?;
    pssh_payload_from_bytes(&decoded)
}

pub fn pssh_payload_from_bytes(decoded: &[u8]) -> Option<Vec<u8>> {
    if decoded.is_empty() {
        return None;
    }
    // PSSH box(es)? The type is at offset 4.
    if decoded.len() >= 8 && &decoded[4..8] == b"pssh" {
        let mut boxes: Vec<([u8; 16], Vec<u8>)> = Vec::new();
        let mut offset = 0usize;
        while offset + 8 <= decoded.len() {
            let size32 = u32::from_be_bytes(decoded[offset..offset + 4].try_into().ok()?) as u64;
            let mut header = 8usize;
            let size = if size32 == 1 {
                if offset + 16 > decoded.len() {
                    return None;
                }
                header = 16;
                u64::from_be_bytes(decoded[offset + 8..offset + 16].try_into().ok()?)
            } else if size32 == 0 {
                (decoded.len() - offset) as u64
            } else {
                size32
            };
            if size < header as u64 + 4 || offset as u64 + size > decoded.len() as u64 {
                return None;
            }
            let end = offset + size as usize;
            if &decoded[offset + 4..offset + 8] != b"pssh" {
                return None;
            }
            let version = decoded[offset + header];
            let after_fullbox = offset + header + 4;
            if after_fullbox + 16 > end {
                return None;
            }
            let mut sysid = [0u8; 16];
            sysid.copy_from_slice(&decoded[after_fullbox..after_fullbox + 16]);
            let mut cursor = after_fullbox + 16;
            if version > 0 {
                if cursor + 4 > end {
                    return None;
                }
                let kid_count =
                    u32::from_be_bytes(decoded[cursor..cursor + 4].try_into().ok()?) as usize;
                cursor += 4;
                let skip = kid_count.checked_mul(16)?;
                if cursor.checked_add(skip)? > end {
                    return None;
                }
                cursor += skip;
            }
            if cursor + 4 > end {
                return None;
            }
            let data_size =
                u32::from_be_bytes(decoded[cursor..cursor + 4].try_into().ok()?) as usize;
            cursor += 4;
            if cursor.checked_add(data_size)? > end {
                return None;
            }
            if data_size > 0 {
                boxes.push((sysid, decoded[cursor..cursor + data_size].to_vec()));
            }
            offset = end;
        }
        if offset != decoded.len() || boxes.is_empty() {
            return None;
        }
        if let Some((_, payload)) = boxes.iter().find(|(id, _)| id == &WIDEVINE_SYSTEM_ID) {
            return Some(payload.clone());
        }
        if let Some((_, payload)) = boxes.iter().find(|(id, _)| id == &PLAYREADY_SYSTEM_ID) {
            return Some(payload.clone());
        }
        return Some(boxes[0].1.clone());
    }
    // Some sources already provide the raw WidevinePsshData payload.
    Some(decoded.to_vec())
}

/// Builds a PSSH v0 box (for tests/debugging).
pub fn build_pssh_box(system_id: &[u8; 16], payload: &[u8]) -> Vec<u8> {
    let size = 32 + payload.len();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(b"pssh");
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(system_id);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:cenc="urn:mpeg:cenc:2013" type="static" mediaPresentationDuration="PT1M0S">
  <Period id="p0" duration="PT1M0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/>
      <ContentProtection schemeIdUri="urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95">
        <cenc:pssh>UFNTSEE=</cenc:pssh>
      </ContentProtection>
      <Representation id="video/1080" bandwidth="5000000" width="1920" height="1080">
        <SegmentTemplate timescale="1000" initialization="video/$RepresentationID$/init.mp4" media="video/$RepresentationID$/seg_$Number%05d$.m4s" startNumber="1">
          <SegmentTimeline>
            <S t="0" d="2000" r="2"/>
            <S d="1000" r="0"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
      <Representation id="video/720" bandwidth="2500000" width="1280" height="720">
        <SegmentTemplate timescale="1000" initialization="video/$RepresentationID$/init.mp4" media="video/$RepresentationID$/seg_$Number%05d$.m4s" startNumber="1">
          <SegmentTimeline>
            <S t="0" d="2000" r="2"/>
            <S d="1000" r="0"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="ja">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed">
        <cenc:pssh>UFNTSEE=</cenc:pssh>
      </ContentProtection>
      <Representation id="audio/192" bandwidth="192002">
        <SegmentTemplate initialization="audio/$RepresentationID$/init.mp4" media="audio/$RepresentationID$/seg_$Number%05d$.m4s" duration="4000" timescale="1000" startNumber="1"/>
      </Representation>
      <Representation id="audio/128" bandwidth="128000">
        <SegmentTemplate initialization="audio/$RepresentationID$/init.mp4" media="audio/$RepresentationID$/seg_$Number%05d$.m4s" duration="4000" timescale="1000" startNumber="1"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    fn sample_pssh() -> String {
        let payload = b"widevine-payload-bytes";
        let box_bytes = build_pssh_box(&PLAYREADY_SYSTEM_ID, payload);
        base64::engine::general_purpose::STANDARD.encode(box_bytes)
    }

    #[test]
    fn parses_timeline_and_selects_quality() {
        let xml = FIXTURE.replace("UFNTSEE=", &sample_pssh());
        let mpd = Mpd::parse(&xml, "https://example.test/manifest.mpd").unwrap();
        let selected = mpd.select_tracks("1080p", "192k").unwrap();
        assert_eq!(selected.video.representation_id, "video/1080");
        assert_eq!(selected.video.label, "1080p");
        assert_eq!(selected.audio.representation_id, "audio/192");
        assert_eq!(selected.audio.bandwidth, 192002);
        let TrackSource::Segmented { init, segments } = selected.video.source else {
            panic!("expected segmented video");
        };
        assert_eq!(init.url, "https://example.test/video/video/1080/init.mp4");
        assert_eq!(segments.len(), 4);
        assert_eq!(
            segments[0].url,
            "https://example.test/video/video/1080/seg_00001.m4s"
        );
        assert_eq!(
            segments[3].url,
            "https://example.test/video/video/1080/seg_00004.m4s"
        );
        let TrackSource::Segmented {
            segments: audio_segs,
            ..
        } = selected.audio.source
        else {
            panic!("expected segmented audio");
        };
        // 60s / 4s = 15 segments.
        assert_eq!(audio_segs.len(), 15);
        let payload = mpd.widevine_pssh_payload().unwrap();
        assert_eq!(payload, b"widevine-payload-bytes");
    }

    #[test]
    fn selects_fallback_quality_and_best() {
        let xml = FIXTURE.replace("UFNTSEE=", &sample_pssh());
        let mpd = Mpd::parse(&xml, "https://example.test/manifest.mpd").unwrap();
        let selected = mpd.select_tracks("2160p", "128k").unwrap();
        assert_eq!(selected.video.representation_id, "video/1080");
        assert_eq!(selected.audio.representation_id, "audio/128");
        let selected = mpd.select_tracks("worst", "best").unwrap();
        assert_eq!(selected.video.representation_id, "video/720");
        assert_eq!(selected.audio.representation_id, "audio/192");
        assert_eq!(selected.audio.label, "192k");
        assert!(mpd.select_tracks("abc", "192k").is_err());
    }

    #[test]
    fn parses_segment_base_single_file() {
        let xml = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:cenc="urn:mpeg:cenc:2013">
          <Period><AdaptationSet mimeType="video/mp4" contentType="video">
            <Representation id="v1" bandwidth="1000" height="720">
              <BaseURL>https://cdn.example.test/video.mp4</BaseURL>
              <SegmentBase indexRange="100-200"><Initialization range="0-99"/></SegmentBase>
              <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"><cenc:pssh>UFNTSEE=</cenc:pssh></ContentProtection>
            </Representation>
          </AdaptationSet>
          <AdaptationSet mimeType="audio/mp4" contentType="audio">
            <Representation id="a1" bandwidth="128000">
              <BaseURL>audio.m4a</BaseURL>
              <SegmentBase indexRange="100-200"><Initialization range="0-99"/></SegmentBase>
            </Representation>
          </AdaptationSet></Period>
        </MPD>"#;
        let mpd = Mpd::parse(xml, "https://example.test/manifest.mpd").unwrap();
        let selected = mpd.select_tracks("720p", "128k").unwrap();
        assert_eq!(
            selected.video.source,
            TrackSource::SingleFile {
                url: "https://cdn.example.test/video.mp4".into()
            }
        );
        assert_eq!(
            selected.audio.source,
            TrackSource::SingleFile {
                url: "https://example.test/audio.m4a".into()
            }
        );
    }

    #[test]
    fn pssh_extraction_handles_mislabeled_box_and_v1() {
        let payload = b"hello-widevine";
        let boxed = build_pssh_box(&PLAYREADY_SYSTEM_ID, payload);
        assert_eq!(pssh_payload_from_bytes(&boxed).unwrap(), payload);
        let wrapped = build_pssh_box(&WIDEVINE_SYSTEM_ID, payload);
        assert_eq!(pssh_payload_from_bytes(&wrapped).unwrap(), payload);
        // v1 box with one KID
        let mut v1 = Vec::new();
        v1.extend_from_slice(&0u32.to_be_bytes());
        v1.extend_from_slice(b"pssh");
        v1.extend_from_slice(&[1, 0, 0, 0]);
        v1.extend_from_slice(&WIDEVINE_SYSTEM_ID);
        v1.extend_from_slice(&1u32.to_be_bytes());
        v1.extend_from_slice(&[0xAA; 16]);
        v1.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        v1.extend_from_slice(payload);
        let size = v1.len() as u32;
        v1[0..4].copy_from_slice(&size.to_be_bytes());
        assert_eq!(pssh_payload_from_bytes(&v1).unwrap(), payload);
    }

    #[test]
    fn expands_templates() {
        assert_eq!(
            expand_template(
                "x/$RepresentationID$/seg_$Number%05d$_$Time%04d$.m4s?b=$Bandwidth$&c=$$",
                "v1",
                192000,
                7,
                123
            )
            .unwrap(),
            "x/v1/seg_00007_0123.m4s?b=192000&c=$"
        );
        assert!(expand_template("bad_$Unknown$", "v", 1, 1, 1).is_err());
    }

    #[test]
    fn negative_repeat_uses_next_timestamp() {
        let xml = r#"<MPD><Period duration="PT10S"><AdaptationSet contentType="video"><Representation id="v" bandwidth="1" height="720">
        <SegmentTemplate initialization="i.mp4" media="$Number$.m4s" timescale="1000"><SegmentTimeline>
        <S t="0" d="1000" r="-1"/><S t="4000" d="1000" r="0"/></SegmentTimeline></SegmentTemplate>
        </Representation></AdaptationSet><AdaptationSet contentType="audio"><Representation id="a" bandwidth="1"><SegmentTemplate initialization="i.mp4" media="$Number$.m4s" timescale="1000"><SegmentTimeline><S t="0" d="1000" r="-1"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
        let mpd = Mpd::parse(xml, "https://e.test/m.mpd").unwrap();
        let selected = mpd.select_tracks("720p", "192k").unwrap();
        let TrackSource::Segmented { segments, .. } = selected.video.source else {
            panic!()
        };
        assert_eq!(segments.len(), 5); // 4x up to t=4000 + 1 last
        let TrackSource::Segmented {
            segments: audio, ..
        } = selected.audio.source
        else {
            panic!()
        };
        assert_eq!(audio.len(), 10);
    }

    #[test]
    fn video_codec_preference_and_fallback() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period duration="PT1M0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v_avc_1080" bandwidth="6000000" height="1080" codecs="avc1.640028">
        <BaseURL>avc1080.mp4</BaseURL>
      </Representation>
      <Representation id="v_hevc_1080" bandwidth="3500000" height="1080" codecs="hvc1.1.6.L120.90">
        <BaseURL>hevc1080.mp4</BaseURL>
      </Representation>
      <Representation id="v_hevc_720" bandwidth="2000000" height="720" codecs="hev1.1.6.L93.90">
        <BaseURL>hevc720.mp4</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let mpd = Mpd::parse(xml, "https://example.test/manifest.mpd").unwrap();

        // Auto picks highest bitrate at 1080p (avc1).
        let auto = mpd
            .select_video_track_with_codec("1080p", VideoCodec::Auto)
            .unwrap();
        assert_eq!(auto.representation_id, "v_avc_1080");

        // Hevc picks hvc1 even though avc1 has higher bitrate at 1080p.
        let hevc = mpd
            .select_video_track_with_codec("1080p", VideoCodec::Hevc)
            .unwrap();
        assert_eq!(hevc.representation_id, "v_hevc_1080");

        // Avc picks avc1.
        let avc = mpd
            .select_video_track_with_codec("1080p", VideoCodec::Avc)
            .unwrap();
        assert_eq!(avc.representation_id, "v_avc_1080");

        // Av1 is unavailable -> falls back to all video candidates (highest bitrate at 1080p).
        let fallback = mpd
            .select_video_track_with_codec("1080p", VideoCodec::Av1)
            .unwrap();
        assert_eq!(fallback.representation_id, "v_avc_1080");

        // Check enum helpers.
        assert_eq!(VideoCodec::Auto.next(), VideoCodec::Avc);
        assert_eq!(VideoCodec::Avc.next(), VideoCodec::Hevc);
        assert_eq!(VideoCodec::Hevc.next(), VideoCodec::Av1);
        assert_eq!(VideoCodec::Av1.next(), VideoCodec::Auto);
        assert_eq!(VideoCodec::Hevc.as_str(), "hevc");
        assert!(VideoCodec::Av1.matches_codecs(Some("av01.0.08M.08")));
        assert!(VideoCodec::Avc.matches_codecs(Some("avc3.640028")));
        assert!(!VideoCodec::Hevc.matches_codecs(None));
    }

    #[test]
    fn multi_period_selects_longest_content_period() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period id="preroll" duration="PT5S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="preroll_v" bandwidth="5000000" height="1080">
        <BaseURL>preroll_video.mp4</BaseURL>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <Representation id="preroll_a" bandwidth="192000">
        <BaseURL>preroll_audio.m4a</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="main" duration="PT24M0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="main_v" bandwidth="5000000" height="1080">
        <BaseURL>main_video.mp4</BaseURL>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <Representation id="main_a" bandwidth="192000">
        <BaseURL>main_audio.m4a</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="postroll" duration="PT10S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="postroll_v" bandwidth="5000000" height="1080">
        <BaseURL>postroll_video.mp4</BaseURL>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <Representation id="postroll_a" bandwidth="192000">
        <BaseURL>postroll_audio.m4a</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let mpd = Mpd::parse(xml, "https://example.test/manifest.mpd").unwrap();
        let selected = mpd.select_tracks("1080p", "192k").unwrap();
        assert_eq!(selected.video.representation_id, "main_v");
        assert_eq!(selected.audio.representation_id, "main_a");
    }

    #[test]
    fn stable_fingerprint_ignores_cdn_host_and_query_tokens() {
        let src_a = TrackSource::Segmented {
            init: Segment {
                url: "https://cdn-a.example.com/v1/ep42/init.mp4?Expires=111&Signature=aaa".into(),
                range: Some((0, 999)),
            },
            segments: vec![
                Segment {
                    url: "https://cdn-a.example.com/v1/ep42/seg_00001.m4s?Expires=111&Signature=aaa#top".into(),
                    range: None,
                },
                Segment {
                    url: "https://cdn-a.example.com/v1/ep42/seg_00002.m4s?Expires=111&Signature=aaa".into(),
                    range: None,
                },
            ],
        };
        let src_b = TrackSource::Segmented {
            init: Segment {
                url: "https://cdn-b.other-edge.net:8443/v1/ep42/init.mp4?Expires=999&Signature=zzz".into(),
                range: Some((0, 999)),
            },
            segments: vec![
                Segment {
                    url: "https://cdn-b.other-edge.net:8443/v1/ep42/seg_00001.m4s?Expires=999&Signature=zzz".into(),
                    range: None,
                },
                Segment {
                    url: "https://cdn-b.other-edge.net:8443/v1/ep42/seg_00002.m4s?Expires=999&Signature=zzz#frag".into(),
                    range: None,
                },
            ],
        };

        let fp_a = src_a.stable_fingerprint("video/1080");
        let fp_b = src_b.stable_fingerprint("video/1080");
        assert_eq!(fp_a.len(), 64);
        assert!(fp_a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(fp_a, fp_b);
        assert_eq!(src_a.fingerprint_material(), src_b.fingerprint_material());

        // Different representation ID -> different digest.
        let fp_diff_rep = src_a.stable_fingerprint("video/720");
        assert_ne!(fp_a, fp_diff_rep);

        // Different segment count -> different digest.
        let src_fewer = TrackSource::Segmented {
            init: Segment {
                url: "https://cdn-a.example.com/v1/ep42/init.mp4?Expires=111".into(),
                range: Some((0, 999)),
            },
            segments: vec![Segment {
                url: "https://cdn-a.example.com/v1/ep42/seg_00001.m4s?Expires=111".into(),
                range: None,
            }],
        };
        assert_ne!(fp_a, src_fewer.stable_fingerprint("video/1080"));
    }
}

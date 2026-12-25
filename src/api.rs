use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, OnceLock},
    time::Duration,
};

use base64::Engine;
use reqwest::{header, Method, RequestBuilder, StatusCode};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio::sync::Mutex;
use url::Url;

use crate::{
    auth::{TokenProvider, STATIC_ORIGIN, STATIC_REFERER, USER_AGENT},
    config::Config,
    error::{CrdlError, Result},
    util::{retry_after_from_headers, EpisodeNumber},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentRef {
    Series(String),
    Episode(String),
}

impl ContentRef {
    pub fn id(&self) -> &str {
        match self {
            ContentRef::Series(id) | ContentRef::Episode(id) => id,
        }
    }
}

/// Extracts the series or episode ID from a Crunchyroll URL. An optional
/// locale prefix such as `/de/` and slug suffixes are tolerated.
pub fn parse_content_url(input: &str) -> Result<ContentRef> {
    let url = Url::parse(input.trim())
        .map_err(|e| CrdlError::InvalidInput(format!("invalid URL {input}: {e}")))?;
    let segments: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    for i in 0..segments.len().saturating_sub(1) {
        match segments[i] {
            "series" => return Ok(ContentRef::Series(clean_id(segments[i + 1]))),
            "watch" => return Ok(ContentRef::Episode(clean_id(segments[i + 1]))),
            _ => {}
        }
    }
    Err(CrdlError::InvalidInput(format!(
        "URL contains neither /series/<id> nor /watch/<id>: {input}"
    )))
}

fn clean_id(raw: &str) -> String {
    raw.split(['?', '#']).next().unwrap_or(raw).to_string()
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
pub struct Version {
    #[serde(default)]
    pub audio_locale: String,
    #[serde(default)]
    pub guid: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Season {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    season_number: i32,
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    season_display_number: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub audio_locales: Vec<String>,
    #[serde(default)]
    pub subtitle_locales: Vec<String>,
    #[serde(default)]
    pub versions: Vec<Version>,
}

impl Season {
    /// Number shown on the website (`season_display_number`). The internal
    /// `season_number` can have gaps and only serves as a fallback.
    pub fn number(&self) -> i32 {
        self.display_number().unwrap_or(self.season_number)
    }

    pub fn display_number(&self) -> Option<i32> {
        parse_display_number(self.season_display_number.as_deref())
    }
}

fn parse_display_number(value: Option<&str>) -> Option<i32> {
    value?.trim().parse().ok().filter(|n| *n > 0)
}

/// Number of episodes counted before this season. Crunchyroll often continues
/// the numbering of the previous season (season 2 starts with episode 13).
fn season_offset(episodes: &[EpisodeInfo]) -> u32 {
    let first = episodes
        .iter()
        .filter_map(|e| Some((e.episode_number.regular()?, e.sequence_number)))
        .min_by_key(|(number, _)| *number);
    match first {
        // Position and number agree: earlier episodes are just not available.
        Some((number, Some(sequence))) if sequence == f64::from(number) => 0,
        Some((number, _)) => number - 1,
        None => 0,
    }
}

/// Unified episode metadata from season listings and `/cms/objects`.
#[derive(Debug, Clone, Default)]
pub struct EpisodeInfo {
    pub id: String,
    pub title: String,
    pub description: String,
    pub audio_locale: String,
    /// Counted from 1 within the season, see [`season_offset`].
    pub episode_number: EpisodeNumber,
    /// Position within the season listing, if known.
    pub sequence_number: Option<f64>,
    pub season_number: i32,
    pub series_title: String,
    pub series_id: String,
    pub season_id: String,
    pub season_title: String,
    pub versions: Vec<Version>,
    pub subtitle_locales: Vec<String>,
    pub closed_captions_available: bool,
    pub availability_starts: String,
    pub thumbnail_url: String,
    /// Original air date (`episode_air_date`, RFC 3339), empty if unknown.
    pub air_date: String,
}

impl EpisodeInfo {
    /// Fills gaps in the episode metadata from the surrounding season listing.
    pub fn fill_from_season(&mut self, season: &Season, series_id: &str) {
        if self.season_number == 0 {
            self.season_number = season.number();
        }
        if self.season_id.trim().is_empty() {
            self.season_id = season.id.clone();
        }
        if self.season_title.trim().is_empty() {
            self.season_title = season.title.clone();
        }
        if self.series_id.trim().is_empty() {
            self.series_id = series_id.to_string();
        }
    }

    /// Returns (locale, contentId/guid) of all dubs. The API's `versions` list
    /// is authoritative; without it, the episode ID serves as a fallback for
    /// the episode's own `audio_locale`.
    pub fn audio_versions(&self, base_content_id: Option<&str>) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for version in &self.versions {
            let locale = version.audio_locale.trim();
            let guid = version.guid.trim();
            if locale.is_empty() || guid.is_empty() {
                continue;
            }
            if out.iter().any(|(l, _)| l.eq_ignore_ascii_case(locale)) {
                continue;
            }
            out.push((locale.to_string(), guid.to_string()));
        }
        if out.is_empty() && !self.audio_locale.trim().is_empty() {
            let base = base_content_id
                .filter(|b| !b.trim().is_empty())
                .unwrap_or(self.id.as_str());
            if !base.trim().is_empty() {
                out.push((self.audio_locale.trim().to_string(), base.to_string()));
            }
        }
        out
    }

    /// Episode ID plus the IDs of all dub versions, for recognizing the
    /// episode regardless of the preferred audio language.
    pub fn all_ids(&self) -> Vec<String> {
        let mut ids = vec![self.id.clone()];
        for (_, id) in self.audio_versions(None) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    pub fn available_audio_locales(&self, base_content_id: Option<&str>) -> Vec<String> {
        self.audio_versions(base_content_id)
            .into_iter()
            .map(|(locale, _)| locale)
            .collect()
    }

    pub fn available_subtitle_locales(&self) -> Vec<String> {
        dedupe_locales(&self.subtitle_locales)
    }

    /// The metadata does not list CC languages per locale. When
    /// `closed_captions_available` is set, the known audio locales are the
    /// candidates; only the playback API provides the exact mapping.
    pub fn cc_candidates(&self, base_content_id: Option<&str>) -> Vec<String> {
        if self.closed_captions_available {
            self.available_audio_locales(base_content_id)
        } else {
            Vec::new()
        }
    }
}

fn dedupe_locales(input: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for locale in input {
        let trimmed = locale.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|l: &String| l.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_string());
        }
    }
    out
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawImageEntry {
    #[serde(default)]
    source: String,
    #[serde(default)]
    width: u64,
    #[serde(default)]
    height: u64,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawImages {
    #[serde(default)]
    thumbnail: Option<Vec<Vec<RawImageEntry>>>,
    #[serde(default)]
    poster_tall: Option<Vec<Vec<RawImageEntry>>>,
    #[serde(default)]
    poster_wide: Option<Vec<Vec<RawImageEntry>>>,
}

impl RawImages {
    fn best_url(&self) -> Option<String> {
        self.thumbnail
            .as_deref()
            .and_then(Self::pick_largest)
            .or_else(|| self.poster_tall.as_deref().and_then(Self::pick_largest))
            .or_else(|| self.poster_wide.as_deref().and_then(Self::pick_largest))
    }

    fn best_poster_url(&self) -> Option<String> {
        self.poster_tall
            .as_deref()
            .and_then(Self::pick_largest)
            .or_else(|| self.thumbnail.as_deref().and_then(Self::pick_largest))
            .or_else(|| self.poster_wide.as_deref().and_then(Self::pick_largest))
    }

    fn poster_tall_url(&self) -> Option<String> {
        self.poster_tall.as_deref().and_then(Self::pick_largest)
    }

    fn pick_largest(groups: &[Vec<RawImageEntry>]) -> Option<String> {
        groups
            .iter()
            .flatten()
            .filter(|entry| !entry.source.trim().is_empty())
            .max_by_key(|entry| entry.width.saturating_mul(entry.height))
            .map(|entry| entry.source.trim().to_string())
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawEpisodeMetadata {
    #[serde(default)]
    audio_locale: Option<String>,
    #[serde(default)]
    episode_number: Option<i32>,
    #[serde(default)]
    sequence_number: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    episode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    season_display_number: Option<String>,
    #[serde(default)]
    season_number: Option<i32>,
    #[serde(default)]
    series_title: Option<String>,
    #[serde(default)]
    series_id: Option<String>,
    #[serde(default)]
    season_id: Option<String>,
    #[serde(default)]
    season_title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    versions: Option<Vec<Version>>,
    #[serde(default)]
    subtitle_locales: Option<Vec<String>>,
    #[serde(default)]
    closed_captions_available: Option<bool>,
    #[serde(default)]
    availability_starts: Option<String>,
    #[serde(default)]
    episode_air_date: Option<String>,
    #[serde(default)]
    images: Option<RawImages>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawEpisode {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    episode_number: Option<i32>,
    #[serde(default)]
    sequence_number: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    episode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    season_display_number: Option<String>,
    #[serde(default)]
    season_number: Option<i32>,
    #[serde(default)]
    series_title: Option<String>,
    #[serde(default)]
    series_id: Option<String>,
    #[serde(default)]
    season_id: Option<String>,
    #[serde(default)]
    season_title: Option<String>,
    #[serde(default)]
    audio_locale: Option<String>,
    #[serde(default)]
    versions: Option<Vec<Version>>,
    #[serde(default)]
    subtitle_locales: Option<Vec<String>>,
    #[serde(default)]
    closed_captions_available: Option<bool>,
    #[serde(default)]
    availability_starts: Option<String>,
    #[serde(default)]
    episode_air_date: Option<String>,
    #[serde(default)]
    images: Option<RawImages>,
    #[serde(default)]
    episode_metadata: Option<RawEpisodeMetadata>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawSeries {
    #[serde(default)]
    images: Option<RawImages>,
}

impl RawEpisode {
    fn into_info(self, fallback_id: &str) -> EpisodeInfo {
        let meta = self.episode_metadata.unwrap_or_default();
        let id = self
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| fallback_id.to_string());
        let thumbnail_url = self
            .images
            .as_ref()
            .and_then(RawImages::best_url)
            .or_else(|| meta.images.as_ref().and_then(RawImages::best_url))
            .unwrap_or_default();
        EpisodeInfo {
            id,
            title: self.title.unwrap_or_default(),
            description: self.description.or(meta.description).unwrap_or_default(),
            audio_locale: self.audio_locale.or(meta.audio_locale).unwrap_or_default(),
            // `episode` carries fractional numbers ("7.5"), `episode_number` does not.
            episode_number: self
                .episode
                .or(meta.episode)
                .and_then(|e| e.parse().ok())
                .or_else(|| {
                    self.episode_number
                        .or(meta.episode_number)
                        .map(EpisodeNumber::from)
                })
                .unwrap_or_default(),
            sequence_number: self.sequence_number.or(meta.sequence_number),
            season_number: parse_display_number(
                self.season_display_number
                    .or(meta.season_display_number)
                    .as_deref(),
            )
            .or(self.season_number)
            .or(meta.season_number)
            .unwrap_or(0),
            series_title: self.series_title.or(meta.series_title).unwrap_or_default(),
            series_id: self.series_id.or(meta.series_id).unwrap_or_default(),
            season_id: self.season_id.or(meta.season_id).unwrap_or_default(),
            season_title: self.season_title.or(meta.season_title).unwrap_or_default(),
            versions: self.versions.or(meta.versions).unwrap_or_default(),
            subtitle_locales: self
                .subtitle_locales
                .or(meta.subtitle_locales)
                .unwrap_or_default(),
            closed_captions_available: self
                .closed_captions_available
                .or(meta.closed_captions_available)
                .unwrap_or(false),
            availability_starts: self
                .availability_starts
                .or(meta.availability_starts)
                .unwrap_or_default(),
            thumbnail_url,
            air_date: self
                .episode_air_date
                .or(meta.episode_air_date)
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub id: String,
    pub kind: ContentRef,
    pub title: String,
    pub description: String,
    pub url: String,
    pub season_count: Option<u32>,
    pub episode_count: Option<u32>,
    pub thumbnail_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipChapter {
    pub title: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Deserialize, Default)]
struct RawSearchBucket {
    #[serde(rename = "type", default)]
    bucket_type: String,
    #[serde(default)]
    items: Vec<RawSearchItem>,
}

#[derive(Debug, Deserialize, Default)]
struct RawSearchSeriesMeta {
    #[serde(default)]
    season_count: Option<u32>,
    #[serde(default)]
    episode_count: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
struct RawSearchItem {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    item_type: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    season_count: Option<u32>,
    #[serde(default)]
    episode_count: Option<u32>,
    #[serde(default)]
    series_metadata: Option<RawSearchSeriesMeta>,
    #[serde(default)]
    images: Option<RawImages>,
}

fn parse_search_buckets(buckets: Vec<RawSearchBucket>) -> Vec<SearchResult> {
    let mut series_results: Vec<SearchResult> = Vec::new();
    let mut episode_results: Vec<SearchResult> = Vec::new();
    let mut series_index: HashMap<String, usize> = HashMap::new();
    let mut episode_index: HashMap<String, usize> = HashMap::new();

    for bucket in buckets {
        let bucket_kind = bucket.bucket_type.trim().to_ascii_lowercase();
        for item in bucket.items {
            let id = item.id.trim().to_string();
            if id.is_empty() {
                continue;
            }
            let raw_type = item.item_type.trim().to_ascii_lowercase();
            let effective_type = if !raw_type.is_empty() {
                raw_type.as_str()
            } else {
                bucket_kind.as_str()
            };
            let is_series = match effective_type {
                "series" => true,
                "episode" => false,
                _ => continue,
            };

            let season_count = item
                .series_metadata
                .as_ref()
                .and_then(|m| m.season_count)
                .or(item.season_count);
            let episode_count = item
                .series_metadata
                .as_ref()
                .and_then(|m| m.episode_count)
                .or(item.episode_count);
            let thumbnail_url = item
                .images
                .as_ref()
                .and_then(RawImages::best_poster_url)
                .unwrap_or_default();

            let (list, index_map) = if is_series {
                (&mut series_results, &mut series_index)
            } else {
                (&mut episode_results, &mut episode_index)
            };

            if let Some(&idx) = index_map.get(&id) {
                let existing = &mut list[idx];
                if existing.title.is_empty() && !item.title.trim().is_empty() {
                    existing.title = item.title.trim().to_string();
                }
                if existing.description.is_empty() && !item.description.trim().is_empty() {
                    existing.description = item.description.trim().to_string();
                }
                if existing.season_count.is_none() {
                    existing.season_count = season_count;
                }
                if existing.episode_count.is_none() {
                    existing.episode_count = episode_count;
                }
                if existing.thumbnail_url.is_empty() && !thumbnail_url.is_empty() {
                    existing.thumbnail_url = thumbnail_url;
                }
                continue;
            }

            let (kind, url) = if is_series {
                (
                    ContentRef::Series(id.clone()),
                    format!("https://www.crunchyroll.com/series/{id}"),
                )
            } else {
                (
                    ContentRef::Episode(id.clone()),
                    format!("https://www.crunchyroll.com/watch/{id}"),
                )
            };
            index_map.insert(id.clone(), list.len());
            list.push(SearchResult {
                id,
                kind,
                title: item.title.trim().to_string(),
                description: item.description.trim().to_string(),
                url,
                season_count,
                episode_count,
                thumbnail_url,
            });
        }
    }

    series_results.extend(episode_results);
    series_results
}

fn deserialize_loose_f64<'de, D>(deserializer: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    })
}

#[derive(Debug, Deserialize, Default)]
struct RawSkipInterval {
    #[serde(default, deserialize_with = "deserialize_loose_f64")]
    start: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_loose_f64")]
    end: Option<f64>,
}

#[derive(Debug, Deserialize, Default)]
struct RawSkipEvents {
    #[serde(default)]
    recap: Option<RawSkipInterval>,
    #[serde(default)]
    intro: Option<RawSkipInterval>,
    #[serde(default)]
    credits: Option<RawSkipInterval>,
    #[serde(default)]
    preview: Option<RawSkipInterval>,
}

fn parse_skip_events(body: &[u8]) -> Vec<SkipChapter> {
    let Ok(raw) = serde_json::from_slice::<RawSkipEvents>(body) else {
        return Vec::new();
    };
    let mut chapters = Vec::new();
    for (slot, title) in [
        (raw.recap, "Recap"),
        (raw.intro, "Opening"),
        (raw.credits, "Ending"),
        (raw.preview, "Preview"),
    ] {
        let Some(interval) = slot else {
            continue;
        };
        let (Some(start), Some(end)) = (interval.start, interval.end) else {
            continue;
        };
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
            continue;
        }
        let start_ms = (start * 1000.0).round() as u64;
        let end_ms = (end * 1000.0).round() as u64;
        if end_ms > start_ms {
            chapters.push(SkipChapter {
                title: title.to_string(),
                start_ms,
                end_ms,
            });
        }
    }
    chapters.sort_by_key(|c| (c.start_ms, c.end_ms));
    chapters
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct SubtitleInfo {
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub url: String,
}

fn deserialize_loose_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::String(s) => Some(s),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

fn deserialize_subtitle_map<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, SubtitleInfo>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: BTreeMap<String, Option<SubtitleInfo>> =
        Option::<BTreeMap<String, Option<SubtitleInfo>>>::deserialize(deserializer)?
            .unwrap_or_default();
    let mut out = BTreeMap::new();
    for (locale, info) in raw {
        if let Some(mut info) = info {
            if info.url.trim().is_empty() {
                continue;
            }
            if info.language.trim().is_empty() {
                info.language = locale.clone();
            }
            if info.format.trim().is_empty() {
                info.format = "vtt".to_string();
            }
            out.insert(locale, info);
        }
    }
    Ok(out)
}

fn deserialize_playback_error<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    use serde_json::Value;
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Null => String::new(),
        Value::Bool(false) => String::new(),
        Value::Bool(true) => "true".to_string(),
        Value::Number(n) => {
            if n.as_i64() == Some(0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s,
        other => other.to_string(),
    })
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PlaybackResponse {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default, deserialize_with = "deserialize_subtitle_map")]
    pub subtitles: BTreeMap<String, SubtitleInfo>,
    #[serde(default, deserialize_with = "deserialize_subtitle_map")]
    pub captions: BTreeMap<String, SubtitleInfo>,
    #[serde(default, deserialize_with = "deserialize_playback_error")]
    pub error: String,
    #[serde(default, deserialize_with = "deserialize_playback_error")]
    pub reason: String,
}

impl PlaybackResponse {
    pub fn normalized(mut self, base_url: &str) -> Self {
        let resolve = |raw: &str| -> String {
            let raw = raw.trim();
            if raw.is_empty() {
                return String::new();
            }
            if raw.starts_with("http://") || raw.starts_with("https://") {
                return raw.to_string();
            }
            Url::parse(base_url)
                .ok()
                .and_then(|b| b.join(raw).ok())
                .map(|u| u.to_string())
                .unwrap_or_else(|| raw.to_string())
        };
        self.url = resolve(&self.url);
        for map in [&mut self.subtitles, &mut self.captions] {
            for info in map.values_mut() {
                info.url = resolve(&info.url);
            }
        }
        self
    }
}

pub fn message_indicates_stream_limit(message: &str) -> bool {
    let upper = message.to_ascii_uppercase();
    upper.contains("TOO_MANY_ACTIVE_STREAMS")
        || upper.contains("TOO MANY ACTIVE STREAMS")
        || upper.contains("TOO MANY SIMULTANEOUS")
}

pub fn message_indicates_rate_limit(message: &str) -> bool {
    let trimmed = message.trim_start();
    trimmed.starts_with("429")
        || trimmed.to_ascii_lowercase().contains("too many requests")
        || trimmed.to_ascii_lowercase().contains("rate limit")
        || trimmed.to_ascii_lowercase().contains("ratelimit")
}

#[derive(Debug, Deserialize, Default)]
struct DataResponse<T> {
    #[serde(default)]
    data: Vec<T>,
}

/// Crunchyroll web API client. `playback`, `license` and `delete_stream` go
/// through the same global mutex, so only one playback/license request is
/// ever in flight per process.
/// Process-wide mutex for all playback, license and stream release
/// requests. Multiple clients/engines in the same process share it too.
fn playback_gate() -> &'static Mutex<()> {
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
}

#[derive(Clone)]
pub struct CrunchyrollClient {
    auth: Arc<TokenProvider>,
}

impl CrunchyrollClient {
    pub fn new(base_url: &str, etp_rt: &str) -> Result<Self> {
        Self::new_with_device_id(base_url, etp_rt, None)
    }

    pub fn new_with_device_id(
        base_url: &str,
        etp_rt: &str,
        device_id: Option<&str>,
    ) -> Result<Self> {
        let auth = TokenProvider::new_with_device_id(base_url, etp_rt, device_id)?;
        Ok(Self { auth })
    }

    pub fn from_config(config: &Config) -> Result<Self> {
        let device_id = (!config.device_id.trim().is_empty()).then_some(config.device_id.as_str());
        Self::new_with_device_id(&config.api_base_url, &config.etp_rt, device_id)
    }

    pub fn http(&self) -> &reqwest::Client {
        self.auth.http()
    }

    pub fn base_url(&self) -> &str {
        self.auth.base_url()
    }

    pub fn device_id(&self) -> &str {
        self.auth.device_id()
    }

    pub fn gate(&self) -> &'static Mutex<()> {
        playback_gate()
    }

    pub async fn validate_credentials(&self) -> Result<()> {
        self.auth.token(true).await.map(|_| ())
    }

    fn endpoint(&self, path: &str, query: &[(&str, &str)]) -> String {
        let mut url = Url::parse(&format!(
            "{}/{}",
            self.auth.base_url(),
            path.trim_start_matches('/')
        ))
        .unwrap_or_else(|_| Url::parse("https://www.crunchyroll.com/").expect("static URL"));
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        url.to_string()
    }

    /// Performs an authenticated request and renews the access token once on
    /// HTTP 401. The body is cloned for the retry.
    async fn send_authed(
        &self,
        method: Method,
        url: &str,
        body: Option<Vec<u8>>,
        extra_headers: &[(&str, String)],
    ) -> Result<(StatusCode, Vec<u8>, Option<Duration>)> {
        let mut force_refresh = false;
        for attempt in 0..2 {
            let token = self.auth.token(force_refresh).await?;
            let mut req = self
                .auth
                .http()
                .request(method.clone(), url)
                .bearer_auth(&token)
                .header(header::USER_AGENT, USER_AGENT);
            for (name, value) in extra_headers {
                req = req.header(*name, value);
            }
            if let Some(bytes) = &body {
                req = req.body(bytes.clone());
            }
            let resp = req.send().await.map_err(|e| {
                CrdlError::Download(format!("Network error during {method} {url}: {e}"))
            })?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                force_refresh = true;
                continue;
            }
            let retry_after = retry_after_from_headers(resp.headers());
            let bytes = resp.bytes().await.map_err(|e| {
                CrdlError::Download(format!("Could not read response from {url}: {e}"))
            })?;
            return Ok((status, bytes.to_vec(), retry_after));
        }
        Err(CrdlError::Auth(
            "Still HTTP 401 after renewing the token".into(),
        ))
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let url = self.endpoint(path, query);
        let (status, body, retry_after) = self.send_authed(Method::GET, &url, None, &[]).await?;
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(CrdlError::RateLimited(
                format!("HTTP 429 for {path}"),
                retry_after,
            ));
        }
        if !status.is_success() {
            let snippet: String = String::from_utf8_lossy(&body)
                .trim()
                .chars()
                .take(300)
                .collect();
            return Err(CrdlError::Download(format!(
                "API request {path} failed (HTTP {}): {snippet}",
                status.as_u16()
            )));
        }
        serde_json::from_slice(&body).map_err(|e| {
            CrdlError::Download(format!("API response from {path} is not valid JSON: {e}"))
        })
    }

    pub async fn seasons(
        &self,
        series_id: &str,
        preferred_audio: &str,
        locale: &str,
    ) -> Result<Vec<Season>> {
        let path = format!("content/v2/cms/series/{series_id}/seasons");
        let response: DataResponse<Season> = self
            .get_json(
                &path,
                &[
                    ("force_locale", ""),
                    ("preferred_audio_language", preferred_audio),
                    ("locale", locale),
                ],
            )
            .await?;
        Ok(response.data)
    }

    /// Episodes of a season, numbered from 1.
    pub async fn season_episodes(
        &self,
        season_id: &str,
        preferred_audio: &str,
        locale: &str,
    ) -> Result<Vec<EpisodeInfo>> {
        let mut episodes = self
            .raw_season_episodes(season_id, preferred_audio, locale)
            .await?;
        let offset = season_offset(&episodes);
        for episode in &mut episodes {
            episode.episode_number = episode.episode_number.shifted_down(offset);
        }
        Ok(episodes)
    }

    async fn raw_season_episodes(
        &self,
        season_id: &str,
        preferred_audio: &str,
        locale: &str,
    ) -> Result<Vec<EpisodeInfo>> {
        let path = format!("content/v2/cms/seasons/{season_id}/episodes");
        let response: DataResponse<RawEpisode> = self
            .get_json(
                &path,
                &[
                    ("preferred_audio_language", preferred_audio),
                    ("locale", locale),
                ],
            )
            .await?;
        Ok(response
            .data
            .into_iter()
            .map(|raw| raw.into_info(""))
            .collect())
    }

    pub async fn episode_info(
        &self,
        episode_id: &str,
        preferred_audio: &str,
        locale: &str,
    ) -> Result<EpisodeInfo> {
        let path = format!("content/v2/cms/objects/{episode_id}");
        let response: DataResponse<RawEpisode> = self
            .get_json(
                &path,
                &[
                    ("ratings", "true"),
                    ("preferred_audio_language", preferred_audio),
                    ("locale", locale),
                ],
            )
            .await?;
        let mut info = response
            .data
            .into_iter()
            .next()
            .map(|raw| raw.into_info(episode_id))
            .ok_or_else(|| CrdlError::Download(format!("Episode {episode_id} was not found")))?;
        // Only the season listing tells where the numbering of the season starts.
        if info.episode_number > EpisodeNumber::from(1) && !info.season_id.trim().is_empty() {
            let season = self
                .raw_season_episodes(&info.season_id, preferred_audio, locale)
                .await?;
            info.episode_number = info.episode_number.shifted_down(season_offset(&season));
        }
        Ok(info)
    }

    /// The series' tall poster (largest size), if Crunchyroll has one.
    pub async fn series_poster_url(&self, series_id: &str, locale: &str) -> Result<Option<String>> {
        let path = format!("content/v2/cms/series/{series_id}");
        let response: DataResponse<RawSeries> = self.get_json(&path, &[("locale", locale)]).await?;
        Ok(response
            .data
            .into_iter()
            .next()
            .and_then(|s| s.images)
            .and_then(|images| images.poster_tall_url()))
    }

    /// Searches the Crunchyroll catalog for series and episodes.
    pub async fn search(
        &self,
        query: &str,
        locale: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let q = query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let limit_str = limit.to_string();
        let response: DataResponse<RawSearchBucket> = self
            .get_json(
                "content/v2/discover/search",
                &[
                    ("q", q),
                    ("n", &limit_str),
                    ("type", "series,episode"),
                    ("locale", locale),
                ],
            )
            .await?;
        Ok(parse_search_buckets(response.data))
    }

    /// Best-effort fetch of skip-events (recap, opening, ending, preview) for
    /// an episode. Missing files, HTTP errors, network errors or invalid JSON
    /// return an empty list so downloads are never aborted.
    pub async fn skip_events(&self, episode_id: &str) -> Result<Vec<SkipChapter>> {
        let id = episode_id.trim();
        if id.is_empty() {
            return Ok(Vec::new());
        }
        let base = self.base_url().trim_end_matches('/');
        let url = if base.eq_ignore_ascii_case("https://www.crunchyroll.com") {
            format!("{STATIC_ORIGIN}/skip-events/production/{id}.json")
        } else {
            format!("{base}/skip-events/production/{id}.json")
        };
        let Ok(resp) = self
            .media_request(&url, None)
            .timeout(Duration::from_secs(15))
            .send()
            .await
        else {
            return Ok(Vec::new());
        };
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let Ok(body) = resp.bytes().await else {
            return Ok(Vec::new());
        };
        Ok(parse_skip_events(&body))
    }

    /// Opens a playback session. Serialized globally via `gate`.
    pub async fn playback(&self, content_id: &str) -> Result<PlaybackResponse> {
        let _guard = self.gate().lock().await;
        let path = format!("playback/v3/{content_id}/web/firefox/play");
        let url = self.endpoint(&path, &[]);
        let (status, body, retry_after) = self.send_authed(Method::GET, &url, None, &[]).await?;
        self.parse_playback_response(status, &body, &url, retry_after)
    }

    fn parse_playback_response(
        &self,
        status: StatusCode,
        body: &[u8],
        url: &str,
        retry_after: Option<Duration>,
    ) -> Result<PlaybackResponse> {
        let text = String::from_utf8_lossy(body);
        let parsed = serde_json::from_str::<PlaybackResponse>(&text).ok();
        if let Some(playback) = parsed {
            let combined = format!("{} {}", playback.error.trim(), playback.reason.trim())
                .trim()
                .to_string();
            if message_indicates_stream_limit(&combined) {
                return Err(CrdlError::StreamLimit(if combined.is_empty() {
                    "TOO_MANY_ACTIVE_STREAMS".into()
                } else {
                    combined
                }));
            }
            if status == StatusCode::TOO_MANY_REQUESTS
                || message_indicates_rate_limit(&combined)
                || playback.error.trim_start().starts_with("429")
            {
                return Err(CrdlError::RateLimited(
                    if combined.is_empty() {
                        format!("HTTP {}", status.as_u16())
                    } else {
                        combined
                    },
                    retry_after,
                ));
            }
            if !status.is_success() {
                let detail = if !combined.is_empty() {
                    combined
                } else {
                    text.trim().chars().take(200).collect()
                };
                // Some error responses contain a `url` field despite the error status;
                // without an error message and success status it is still an error.
                if !detail.is_empty() {
                    return Err(CrdlError::Download(format!(
                        "Playback failed (HTTP {}): {}",
                        status.as_u16(),
                        detail
                    )));
                }
                return Err(CrdlError::Download(format!(
                    "Playback failed (HTTP {}): {}",
                    status.as_u16(),
                    url
                )));
            }
            if !playback.error.trim().is_empty() {
                return Err(CrdlError::Download(format!(
                    "Playback error: {}{}",
                    playback.error.trim(),
                    if playback.reason.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", playback.reason.trim())
                    }
                )));
            }
            if playback.url.trim().is_empty() || playback.token.trim().is_empty() {
                return Err(CrdlError::Download(
                    "Playback response contains no manifest URL or no video token".into(),
                ));
            }
            return Ok(playback.normalized(self.auth.base_url()));
        }

        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(CrdlError::RateLimited(
                format!("HTTP 429 during playback {url}"),
                retry_after,
            ));
        }
        let snippet: String = text.trim().chars().take(300).collect();
        if !status.is_success() {
            return Err(CrdlError::Download(format!(
                "Playback failed (HTTP {}): {}",
                status.as_u16(),
                snippet
            )));
        }
        Err(CrdlError::Download(format!(
            "Playback response is not valid JSON: {}",
            snippet
        )))
    }

    /// Ends a playback session. Also goes through `gate`.
    pub async fn delete_stream(&self, content_id: &str, video_token: &str) -> Result<()> {
        let _guard = self.gate().lock().await;
        let path = format!("playback/v1/token/{content_id}/{video_token}");
        let url = self.endpoint(&path, &[]);
        let (status, body, _) = self.send_authed(Method::DELETE, &url, None, &[]).await?;
        if status == StatusCode::NO_CONTENT || status == StatusCode::OK {
            return Ok(());
        }
        let snippet: String = String::from_utf8_lossy(&body)
            .trim()
            .chars()
            .take(200)
            .collect();
        Err(CrdlError::Download(format!(
            "Could not release stream (HTTP {}): {}",
            status.as_u16(),
            snippet
        )))
    }

    /// Sends the Widevine challenge to Crunchyroll and returns the raw
    /// license response bytes (decoded Base64 from `license`).
    /// Serialized globally via `gate`.
    pub async fn license(
        &self,
        content_id: &str,
        video_token: &str,
        challenge: &[u8],
    ) -> Result<Vec<u8>> {
        let _guard = self.gate().lock().await;
        let url = self.endpoint("license/v1/license/widevine", &[]);
        let headers = vec![
            ("Content-Type", "application/octet-stream".to_string()),
            ("X-Cr-Content-Id", content_id.to_string()),
            ("X-Cr-Video-Token", video_token.to_string()),
            ("Origin", STATIC_ORIGIN.to_string()),
            ("Referer", STATIC_REFERER.to_string()),
        ];
        let (status, body, retry_after) = self
            .send_authed(Method::POST, &url, Some(challenge.to_vec()), &headers)
            .await?;
        let text = String::from_utf8_lossy(&body);
        let upper = text.to_ascii_uppercase();
        if message_indicates_stream_limit(&text) {
            return Err(CrdlError::StreamLimit(
                text.trim().chars().take(300).collect(),
            ));
        }
        if status == StatusCode::TOO_MANY_REQUESTS || message_indicates_rate_limit(&text) {
            return Err(CrdlError::RateLimited(
                format!(
                    "License request: {}",
                    text.trim().chars().take(300).collect::<String>()
                ),
                retry_after,
            ));
        }
        if !status.is_success() {
            return Err(CrdlError::Widevine(format!(
                "License server responded with HTTP {}: {}",
                status.as_u16(),
                text.trim().chars().take(300).collect::<String>()
            )));
        }
        if upper.contains("TOO_MANY_ACTIVE_STREAMS") {
            return Err(CrdlError::StreamLimit(text.trim().to_string()));
        }
        #[derive(Deserialize)]
        struct LicenseEnvelope {
            #[serde(default)]
            license: String,
        }
        let envelope: LicenseEnvelope = serde_json::from_str(&text).map_err(|e| {
            CrdlError::Widevine(format!(
                "License response is not valid JSON: {e} ({})",
                text.trim().chars().take(200).collect::<String>()
            ))
        })?;
        if envelope.license.trim().is_empty() {
            return Err(CrdlError::Widevine(format!(
                "License response contains no `license` field: {}",
                text.trim().chars().take(300).collect::<String>()
            )));
        }
        base64::engine::general_purpose::STANDARD
            .decode(envelope.license.trim())
            .map_err(|e| CrdlError::Widevine(format!("License Base64 is invalid: {e}")))
    }

    /// Loads a manifest with a bearer token (the playback URLs require it).
    pub async fn get_manifest(&self, manifest_url: &str) -> Result<Vec<u8>> {
        let (status, body, retry_after) = self
            .send_authed(Method::GET, manifest_url, None, &[])
            .await?;
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(CrdlError::RateLimited(
                format!("HTTP 429 while loading manifest {manifest_url}"),
                retry_after,
            ));
        }
        if !status.is_success() {
            let snippet: String = String::from_utf8_lossy(&body)
                .trim()
                .chars()
                .take(200)
                .collect();
            return Err(CrdlError::Download(format!(
                "Could not load manifest (HTTP {}): {}",
                status.as_u16(),
                snippet
            )));
        }
        if body.is_empty() {
            return Err(CrdlError::Download(
                "Manifest request returned an empty response".into(),
            ));
        }
        Ok(body)
    }

    /// Builds a GET request for media segments/files with the Crunchyroll
    /// static headers. The caller may optionally set a `Range` header.
    pub fn media_request(&self, url: &str, range: Option<&str>) -> RequestBuilder {
        let mut req = self
            .auth
            .http()
            .get(url)
            .header(header::USER_AGENT, USER_AGENT)
            .header(header::ORIGIN, STATIC_ORIGIN)
            .header(header::REFERER, STATIC_REFERER);
        if let Some(range) = range {
            req = req.header(header::RANGE, range);
        }
        req
    }
}

/// Parses `Range: bytes=start-end` (inclusive) from an MPD.
pub fn parse_http_byte_range(spec: &str) -> Result<(u64, u64)> {
    let parts: Vec<&str> = spec.trim().split('-').collect();
    if parts.len() != 2 {
        return Err(CrdlError::InvalidInput(format!(
            "invalid byte range: {spec}"
        )));
    }
    let start: u64 = parts[0]
        .trim()
        .parse()
        .map_err(|_| CrdlError::InvalidInput(format!("invalid byte range: {spec}")))?;
    let end: u64 = parts[1]
        .trim()
        .parse()
        .map_err(|_| CrdlError::InvalidInput(format!("invalid byte range: {spec}")))?;
    if end < start {
        return Err(CrdlError::InvalidInput(format!(
            "invalid byte range (end before start): {spec}"
        )));
    }
    Ok((start, end))
}

/// Allows waiting for a cooldown explicitly without having to work around
/// the timing logic in tests.
pub async fn sleep(duration: Duration) {
    if !duration.is_zero() {
        tokio::time::sleep(duration).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn season_offset_restarts_continued_numbering() {
        let offset = |episodes: &[(&str, Option<f64>)]| {
            let episodes: Vec<EpisodeInfo> = episodes
                .iter()
                .map(|(number, sequence_number)| EpisodeInfo {
                    episode_number: number.parse().unwrap(),
                    sequence_number: *sequence_number,
                    ..Default::default()
                })
                .collect();
            season_offset(&episodes)
        };
        assert_eq!(offset(&[("14", Some(2.0)), ("13", Some(1.0))]), 12);
        assert_eq!(offset(&[("12.5", Some(1.0)), ("13", Some(2.0))]), 12);
        assert_eq!(offset(&[("13", None)]), 12);
        assert_eq!(offset(&[("1", Some(1.0)), ("7.5", Some(8.0))]), 0);
        assert_eq!(offset(&[("2", Some(2.0))]), 0, "episode 1 is unavailable");
        assert_eq!(offset(&[]), 0);
    }

    #[test]
    fn parses_content_urls_with_locale_and_slug() {
        assert_eq!(
            parse_content_url("https://www.crunchyroll.com/de/series/GY12345/title").unwrap(),
            ContentRef::Series("GY12345".into())
        );
        assert_eq!(
            parse_content_url("https://www.crunchyroll.com/watch/GE999/episode-1").unwrap(),
            ContentRef::Episode("GE999".into())
        );
        assert!(parse_content_url("https://www.crunchyroll.com/de").is_err());
        assert!(parse_content_url("not a url").is_err());
    }

    #[test]
    fn playback_error_deserialization_is_polymorphic() {
        for json in [
            r#"{"error":false,"url":"u","token":"t"}"#,
            r#"{"error":null,"url":"u","token":"t"}"#,
            r#"{"error":0,"url":"u","token":"t"}"#,
        ] {
            let p: PlaybackResponse = serde_json::from_str(json).unwrap();
            assert!(p.error.is_empty());
            assert_eq!(p.url, "u");
        }
        let p: PlaybackResponse =
            serde_json::from_str(r#"{"error":"TOO_MANY_ACTIVE_STREAMS","reason":"busy"}"#).unwrap();
        assert!(message_indicates_stream_limit(&format!(
            "{} {}",
            p.error, p.reason
        )));
        let p: PlaybackResponse =
            serde_json::from_str(r#"{"error":"429 Too Many Requests"}"#).unwrap();
        assert!(message_indicates_rate_limit(&p.error));
    }

    #[test]
    fn byte_range_parsing() {
        assert_eq!(parse_http_byte_range("0-1837").unwrap(), (0, 1837));
        assert!(parse_http_byte_range("5-2").is_err());
    }

    #[test]
    fn extracts_largest_thumbnail_with_poster_fallback() {
        let json = r#"{
            "id": "GEP1",
            "title": "Episode 1",
            "images": {
                "thumbnail": [[
                    {"source": "https://img.example/small.jpg", "width": 320, "height": 180},
                    {"source": "https://img.example/hd.jpg", "width": 1920, "height": 1080},
                    {"source": "https://img.example/med.jpg", "width": 640, "height": 360}
                ]]
            }
        }"#;
        let raw: RawEpisode = serde_json::from_str(json).unwrap();
        let info = raw.into_info("");
        assert_eq!(info.thumbnail_url, "https://img.example/hd.jpg");

        // Fallback to poster_tall inside episode_metadata when thumbnail is null/absent.
        let fallback_json = r#"{
            "id": "GEP2",
            "images": { "thumbnail": null },
            "episode_metadata": {
                "images": {
                    "poster_tall": [[
                        {"source": "https://img.example/p1.jpg", "width": 240, "height": 360},
                        {"source": "https://img.example/p2.jpg", "width": 480, "height": 720}
                    ]]
                }
            }
        }"#;
        let raw2: RawEpisode = serde_json::from_str(fallback_json).unwrap();
        let info2 = raw2.into_info("");
        assert_eq!(info2.thumbnail_url, "https://img.example/p2.jpg");
    }

    #[test]
    fn parses_and_deduplicates_search_response_series_first() {
        let json = r#"{
            "data": [
                {
                    "type": "top_results",
                    "items": [
                        {
                            "id": "GEP1",
                            "type": "episode",
                            "title": "Pilot",
                            "description": "First ep"
                        },
                        {
                            "id": "GSER1",
                            "type": "series",
                            "title": "Solo Leveling",
                            "description": ""
                        }
                    ]
                },
                {
                    "type": "series",
                    "items": [
                        {
                            "id": "GSER1",
                            "type": "series",
                            "title": "Solo Leveling",
                            "description": "Hunters enter gates",
                            "series_metadata": {
                                "season_count": 2,
                                "episode_count": 25
                            },
                            "images": {
                                "poster_tall": [[
                                    {"source": "https://img.example/solo-sm.jpg", "width": 240, "height": 360},
                                    {"source": "https://img.example/solo-lg.jpg", "width": 480, "height": 720}
                                ]],
                                "poster_wide": [[
                                    {"source": "https://img.example/solo-wide.jpg", "width": 1920, "height": 1080}
                                ]]
                            }
                        },
                        {
                            "id": "GSER2",
                            "title": "Frieren",
                            "description": "After the journey",
                            "series_metadata": {
                                "season_count": 1,
                                "episode_count": 28
                            },
                            "images": {
                                "poster_wide": [[
                                    {"source": "https://img.example/frieren-wide.jpg", "width": 1280, "height": 720}
                                ]]
                            }
                        }
                    ]
                },
                {
                    "type": "episode",
                    "items": [
                        {
                            "id": "GEP1",
                            "type": "episode",
                            "title": "Pilot",
                            "images": {
                                "thumbnail": [[
                                    {"source": "https://img.example/ep1-thumb.jpg", "width": 640, "height": 360}
                                ]]
                            }
                        },
                        {
                            "id": "GEP2",
                            "type": "episode",
                            "title": "Second"
                        }
                    ]
                }
            ]
        }"#;
        let resp: DataResponse<RawSearchBucket> = serde_json::from_str(json).unwrap();
        let results = parse_search_buckets(resp.data);
        assert_eq!(results.len(), 4);
        assert_eq!(
            results[0],
            SearchResult {
                id: "GSER1".into(),
                kind: ContentRef::Series("GSER1".into()),
                title: "Solo Leveling".into(),
                description: "Hunters enter gates".into(),
                url: "https://www.crunchyroll.com/series/GSER1".into(),
                season_count: Some(2),
                episode_count: Some(25),
                thumbnail_url: "https://img.example/solo-lg.jpg".into(),
            }
        );
        assert_eq!(results[1].id, "GSER2");
        assert_eq!(results[1].kind, ContentRef::Series("GSER2".into()));
        assert_eq!(results[1].url, "https://www.crunchyroll.com/series/GSER2");
        assert_eq!(
            results[1].thumbnail_url,
            "https://img.example/frieren-wide.jpg"
        );
        assert_eq!(results[2].id, "GEP1");
        assert_eq!(results[2].kind, ContentRef::Episode("GEP1".into()));
        assert_eq!(results[2].url, "https://www.crunchyroll.com/watch/GEP1");
        assert_eq!(
            results[2].thumbnail_url,
            "https://img.example/ep1-thumb.jpg"
        );
        assert_eq!(results[3].id, "GEP2");
        assert_eq!(results[3].kind, ContentRef::Episode("GEP2".into()));
        assert!(results[3].thumbnail_url.is_empty());
    }

    #[test]
    fn parses_skip_events_and_handles_invalid_data_gracefully() {
        let json = br#"{
            "credits": {"start": 1320.5, "end": 1410.0},
            "intro": {"start": "90.0", "end": "180.25"},
            "recap": {"start": 0, "end": 42.5},
            "preview": {"start": 1410.0, "end": 1440.0}
        }"#;
        let chapters = parse_skip_events(json);
        assert_eq!(
            chapters,
            vec![
                SkipChapter {
                    title: "Recap".into(),
                    start_ms: 0,
                    end_ms: 42_500,
                },
                SkipChapter {
                    title: "Opening".into(),
                    start_ms: 90_000,
                    end_ms: 180_250,
                },
                SkipChapter {
                    title: "Ending".into(),
                    start_ms: 1_320_500,
                    end_ms: 1_410_000,
                },
                SkipChapter {
                    title: "Preview".into(),
                    start_ms: 1_410_000,
                    end_ms: 1_440_000,
                },
            ]
        );

        // Invalid intervals (end <= start, negative, null) are skipped; garbage returns empty.
        let invalid = br#"{
            "intro": {"start": 100.0, "end": 100.0},
            "credits": {"start": 200.0, "end": 150.0},
            "recap": {"start": -5.0, "end": 10.0},
            "preview": null
        }"#;
        assert!(parse_skip_events(invalid).is_empty());
        assert!(parse_skip_events(b"<html>404 Not Found</html>").is_empty());
    }

    #[test]
    fn client_from_config_propagates_device_id() {
        let cfg = Config {
            etp_rt: "test-cookie".into(),
            device_id: "persisted-device-id".into(),
            ..Config::default()
        };
        let client = CrunchyrollClient::from_config(&cfg).unwrap();
        assert_eq!(client.device_id(), "persisted-device-id");
    }
}

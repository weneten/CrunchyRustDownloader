use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex as StdMutex, OnceLock,
    },
    time::{Duration, Instant},
};

use clap::ValueEnum;
use futures::{stream, StreamExt, TryStreamExt};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use tokio::{
    io::AsyncWriteExt,
    sync::{mpsc::UnboundedSender, watch, Mutex, MutexGuard},
};
use url::Url;

use crate::{
    api::{
        parse_content_url, ContentRef, CrunchyrollClient, EpisodeInfo, PlaybackResponse, Season,
        SubtitleInfo,
    },
    archive::{is_non_empty_file, Archive, ArchiveEntry},
    config::Config,
    cuts::{self, Comparison},
    decrypt::decrypt_file_with_fallback,
    error::{CrdlError, Result},
    fonts,
    manifest::{Mpd, Segment, SelectedTrack, TrackSource, VideoCodec},
    mux::{self, AudioInput, EpisodeMetadata, MuxExtras, MuxRequest, SubtitleInput},
    util::{
        canonical_locale, clean_season_title, contains_all, format_bytes, format_bytes_speed,
        format_duration, is_all_token, parse_languages, render_output_template,
        retry_after_from_headers, same_locale, sanitize_component, DifferentCuts, EpisodeNumber,
        EpisodeSpec, FilenameChars, OutputMeta, SeasonSpec, TrackNameLang,
    },
    widevine::{self, content_keys, ContentKey, Device},
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub season: Option<SeasonSpec>,
    pub all_seasons: bool,
    pub episode: Option<EpisodeSpec>,
}

impl Selection {
    pub fn validate(&self) -> Result<()> {
        if self.all_seasons && self.season.is_some() {
            return Err(CrdlError::InvalidInput(
                "--all-seasons and --season cannot be used together".into(),
            ));
        }
        if let Some(s) = &self.season {
            s.validate()?;
        }
        if let Some(e) = &self.episode {
            e.validate()?;
        }
        Ok(())
    }
}

/// A media track the episode will consist of.
#[derive(Debug, Clone)]
pub struct PlannedTrack {
    /// Stable for the whole episode, unlike `name`, which gains the selected
    /// quality once the manifest is known.
    pub key: String,
    pub name: String,
    /// Bitrate from the manifest, used to weight the overall progress.
    /// 0 while the manifest has not been loaded yet.
    pub bandwidth: u64,
    /// Work that is already done from an earlier, interrupted run.
    pub done: u64,
    pub total: u64,
    pub bytes_done: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackStatus {
    Waiting,
    Preparing,
    Downloading,
    Decrypting,
    Done,
}

#[derive(Debug, Clone)]
pub enum DownloadEvent {
    Log(String),
    EpisodeStarted {
        label: String,
        title: String,
        season: i32,
        episode: EpisodeNumber,
    },
    Stage {
        label: String,
        stage: String,
    },
    Cooldown {
        label: String,
        remaining_secs: u64,
        attempt: u32,
    },
    /// All tracks of the episode, in display order. Sent once the languages are
    /// selected and again with quality and size once all manifests are loaded.
    TracksPlanned {
        tracks: Vec<PlannedTrack>,
    },
    TrackStatus {
        key: String,
        status: TrackStatus,
    },
    Progress {
        label: String,
        /// Matches `PlannedTrack::key`.
        key: String,
        done: u64,
        total: u64,
        bytes_done: u64,
        bytes_per_sec: f64,
    },
    EpisodeFinished {
        label: String,
        output: String,
        skipped: bool,
        /// ASS fonts that could not be embedded as the original font.
        missing_fonts: Vec<String>,
    },
    EpisodeFailed {
        label: String,
        error: String,
    },
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub audio_langs: Vec<String>,
    pub subs_langs: Vec<String>,
    pub cc_langs: Vec<String>,
    pub main_audio_lang: Option<String>,
    pub main_subs_lang: Option<String>,
    pub track_name_lang: TrackNameLang,
    pub metadata_lang: String,
    pub video_quality: String,
    pub video_codec: VideoCodec,
    pub audio_quality: String,
    pub output_template: String,
    pub clean_season_titles: bool,
    pub filename_chars: FilenameChars,
    pub different_cuts: DifferentCuts,
    pub output_dir: PathBuf,
    pub download_delay: Duration,
    pub cooldown: Duration,
    pub max_retries: u32,
    pub workers: usize,
    pub parallel_tracks: usize,
    pub segment_retry_base: Duration,
    pub resume: bool,
    pub overwrite: bool,
    pub embed_chapters: bool,
    pub embed_cover: bool,
    pub auto_fonts: bool,
    pub font_dirs: Vec<PathBuf>,
    pub attachments: Vec<PathBuf>,
    pub ffmpeg: PathBuf,
    pub quiet: bool,
    pub verbose: bool,
    pub debug_manifest: bool,
    pub interactive_ui: bool,
    pub event_tx: Option<UnboundedSender<DownloadEvent>>,
    /// Set to `true` to cancel. Open playback streams are still released.
    pub cancel: Option<watch::Receiver<bool>>,
}

impl DownloadOptions {
    /// Derives the default options from the configuration.
    pub fn from_config(config: &Config, ffmpeg: PathBuf) -> Result<Self> {
        let video_codec = if config.video_codec.trim().is_empty() {
            VideoCodec::Auto
        } else {
            VideoCodec::from_str(&config.video_codec, true).map_err(|_| {
                CrdlError::Config(format!(
                    "Invalid video_codec '{}' (allowed: auto, avc, h264, hevc, h265, av1)",
                    config.video_codec
                ))
            })?
        };
        Ok(Self {
            audio_langs: parse_languages(&config.audio_lang),
            subs_langs: parse_languages(&config.subs_lang),
            cc_langs: parse_languages(&config.cc_lang),
            main_audio_lang: config.effective_main_audio(),
            main_subs_lang: config.effective_main_subs(),
            track_name_lang: config.track_name_lang,
            metadata_lang: config.request_locale(),
            video_quality: config.video_quality.clone(),
            video_codec,
            audio_quality: config.audio_quality.clone(),
            output_template: config.resolved_output_template().to_string(),
            clean_season_titles: config.clean_season_titles,
            filename_chars: config.filename_chars,
            different_cuts: config.different_cuts,
            output_dir: config.output_dir_path(),
            download_delay: config.download_delay()?,
            cooldown: config.cooldown()?,
            max_retries: config.max_retries,
            workers: config.workers,
            parallel_tracks: config.parallel_tracks,
            segment_retry_base: config.segment_retry_base(),
            resume: config.resume,
            overwrite: false,
            embed_chapters: config.embed_chapters,
            embed_cover: config.embed_cover,
            auto_fonts: config.auto_fonts,
            font_dirs: config.font_dir_paths(),
            attachments: config.attachment_paths(),
            ffmpeg,
            quiet: false,
            verbose: false,
            debug_manifest: false,
            interactive_ui: false,
            event_tx: None,
            cancel: None,
        })
    }
}

#[derive(Debug, Clone)]
struct ActiveStream {
    content_id: String,
    token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct TrackState {
    fingerprint: String,
    init_done: bool,
    segments_done: usize,
    bytes_written: u64,
    complete: bool,
    decrypted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ResumeState {
    episode_id: String,
    tracks: BTreeMap<String, TrackState>,
}

impl ResumeState {
    fn for_episode(episode_id: &str) -> Self {
        Self {
            episode_id: episode_id.to_string(),
            tracks: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct VersionSession {
    locale: String,
    content_id: String,
    keys: Vec<ContentKey>,
    audio_track: SelectedTrack,
    video_track: Option<SelectedTrack>,
}

#[derive(Debug, Clone, Default)]
struct CollectedSubtitles {
    /// Full dialogue subtitles (from sessions where `sub_locale != audio_locale`).
    full: BTreeMap<String, SubtitleInfo>,
    /// Dub-matched subtitles (from sessions where `sub_locale == audio_locale`);
    /// on Crunchyroll these are often Signs & Songs / forced tracks.
    dub: BTreeMap<String, SubtitleInfo>,
    /// Closed captions (`playback.captions`).
    captions: BTreeMap<String, SubtitleInfo>,
}

/// What the playback sessions of an episode returned so far. Kept across
/// rate-limit retries: Crunchyroll limits the number of playback requests, so
/// reopening finished languages would run into the same limit again.
#[derive(Debug, Default)]
struct PreparedEpisode {
    /// Held from the first playback request until all sessions are closed, also
    /// during a cooldown: other episodes would only run into the same limit.
    gate: Option<MutexGuard<'static, ()>>,
    /// All sessions were opened and closed; only media is left to download.
    complete: bool,
    /// In the order of the selected audio languages.
    sessions: Vec<VersionSession>,
    /// Per opened version, with the index of its session. Versions opened only
    /// for their subtitles/CC have none.
    subtitles: Vec<(Option<usize>, CollectedSubtitles)>,
    /// Content IDs opened only for their subtitles/CC.
    extra_ids: Vec<String>,
}

impl PreparedEpisode {
    fn opened(&self) -> usize {
        self.sessions.len() + self.extra_ids.len()
    }
}

fn subtitle_url_identity(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(url) = Url::parse(trimmed) {
        url.path().to_string()
    } else {
        trimmed
            .split(['?', '#'])
            .next()
            .unwrap_or(trimmed)
            .to_string()
    }
}

/// One MKV of an episode: usually the only one, plus one for every version that is
/// cut differently.
struct OutputFile {
    label: String,
    path: PathBuf,
    /// Languages of a differently cut version; empty for the episode itself.
    cut: String,
    /// The version the picture and the chapters come from.
    content_id: String,
    /// For the subtitle files.
    dir: PathBuf,
    video: PathBuf,
    audios: Vec<AudioInput>,
    subtitles: CollectedSubtitles,
}

impl CollectedSubtitles {
    /// The tracks of several versions. For each locale the first one counts.
    fn join<'a>(versions: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut out = Self::default();
        for version in versions {
            for (from, to) in [
                (&version.full, &mut out.full),
                (&version.dub, &mut out.dub),
                (&version.captions, &mut out.captions),
            ] {
                for (locale, info) in from {
                    to.entry(locale.clone()).or_insert_with(|| info.clone());
                }
            }
        }
        out
    }

    fn merge(&mut self, playback: &PlaybackResponse, session_audio_locale: &str) {
        for (locale, info) in &playback.subtitles {
            if info.url.trim().is_empty() {
                continue;
            }
            if same_locale(locale, session_audio_locale) {
                self.dub
                    .entry(locale.clone())
                    .or_insert_with(|| info.clone());
            } else {
                self.full
                    .entry(locale.clone())
                    .or_insert_with(|| info.clone());
            }
        }
        for (locale, info) in &playback.captions {
            if !info.url.trim().is_empty() {
                self.captions
                    .entry(locale.clone())
                    .or_insert_with(|| info.clone());
            }
        }
    }

    /// Splits merged subtitle tracks into `(regular, forced, captions)` maps.
    /// Whenever both a full subtitle (from another audio version) and a
    /// distinct dub-matched subtitle exist for the same locale, both are kept:
    /// full in `regular` and Signs & Songs in `forced`. If their URL paths are
    /// identical, only one regular track is kept.
    fn resolve(
        self,
    ) -> (
        BTreeMap<String, SubtitleInfo>,
        BTreeMap<String, SubtitleInfo>,
        BTreeMap<String, SubtitleInfo>,
    ) {
        let mut regular = self.full;
        let mut forced = BTreeMap::new();
        for (locale, dub_info) in self.dub {
            let existing_key = regular.keys().find(|k| same_locale(k, &locale)).cloned();
            match existing_key {
                Some(key) => {
                    if subtitle_url_identity(&regular[&key].url)
                        != subtitle_url_identity(&dub_info.url)
                    {
                        forced.insert(key, dub_info);
                    }
                }
                None => {
                    regular.insert(locale, dub_info);
                }
            }
        }
        (regular, forced, self.captions)
    }
}

#[derive(Debug, Clone, Default)]
pub struct TrackSelection {
    pub selected: Vec<String>,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
    pub main_index: Option<usize>,
    pub main_fallback: bool,
}

fn canonical_available(locales: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for locale in locales {
        let trimmed = locale.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn find_canonical(available: &[String], wanted: &str) -> Option<String> {
    available
        .iter()
        .find(|l| same_locale(l, wanted.trim()))
        .cloned()
}

/// Resolves requested languages (incl. `ALL`) against the available locales
/// and applies the main language (first position + default). Missing
/// languages always produce a warning; the main language never silently
/// falls back to another track.
pub fn resolve_track_selection(
    available_raw: &[String],
    requested: &[String],
    main: Option<&str>,
    kind: &str,
    preferred_default: &str,
    ensure_one: bool,
) -> TrackSelection {
    let available = canonical_available(available_raw.iter().cloned());
    let mut out = TrackSelection::default();

    if available.is_empty() {
        if let Some(main_req) = main {
            out.warnings.push(format!(
                "{kind}: main language '{main_req}' not available because there are no {kind} tracks."
            ));
            out.main_fallback = true;
        }
        return out;
    }

    if requested.is_empty() && main.is_none() {
        if ensure_one {
            out.selected.push(available[0].clone());
            out.main_index = Some(0);
        }
        return out;
    }

    let all_flag = contains_all(requested);
    let explicit: Vec<&String> = requested.iter().filter(|l| !is_all_token(l)).collect();
    let main_trimmed = main.map(str::trim).filter(|s| !s.is_empty());

    if all_flag {
        for loc in &explicit {
            match find_canonical(&available, loc) {
                Some(canon) => {
                    if !out.selected.contains(&canon) {
                        out.selected.push(canon);
                    }
                }
                None => out.warnings.push(format!(
                    "{kind}: requested language '{loc}' is not available, skipped."
                )),
            }
        }
        if out.selected.is_empty() {
            if let Some(pref) = find_canonical(&available, preferred_default) {
                out.selected.push(pref);
            }
        }
        for loc in &available {
            if !out.selected.contains(loc) {
                out.selected.push(loc.clone());
            }
        }
        if let Some(main_req) = main_trimmed {
            let _ = main_req;
        }
    } else {
        for loc in &explicit {
            match find_canonical(&available, loc) {
                Some(canon) => {
                    if !out.selected.contains(&canon) {
                        out.selected.push(canon);
                    }
                }
                None => out.warnings.push(format!(
                    "{kind}: requested language '{loc}' is not available, skipped."
                )),
            }
        }
        if out.selected.is_empty() && ensure_one && main_trimmed.is_none() {
            out.warnings.push(format!(
                "{kind}: none of the requested languages is available; using first available language '{}'.",
                available[0]
            ));
            out.selected.push(available[0].clone());
        }
    }

    if let Some(main_req) = main_trimmed {
        if let Some(canon_main) = find_canonical(&available, main_req) {
            if !out.selected.contains(&canon_main) {
                if !out.selected.is_empty() {
                    out.notes.push(format!(
                        "{kind}: main language '{canon_main}' is available and is additionally included as default."
                    ));
                } else {
                    out.notes.push(format!(
                        "{kind}: main language '{canon_main}' is used as default."
                    ));
                }
                out.selected.insert(0, canon_main);
            } else {
                out.selected.retain(|l| !same_locale(l, &canon_main));
                out.selected.insert(0, canon_main);
            }
            out.main_index = Some(0);
        } else {
            let fallback = out
                .selected
                .first()
                .cloned()
                .or_else(|| available.first().cloned());
            match fallback {
                Some(fb) => {
                    if ensure_one && out.selected.is_empty() {
                        out.selected.push(fb.clone());
                    }
                    out.warnings.push(format!(
                        "{kind}: main language '{main_req}' is not available. Falling back to '{}' as default.",
                        out.selected.first().unwrap_or(&fb)
                    ));
                    out.main_fallback = true;
                    out.main_index = if out.selected.is_empty() {
                        None
                    } else {
                        Some(0)
                    };
                }
                None => {
                    out.warnings.push(format!(
                        "{kind}: main language '{main_req}' is not available; no matching track found."
                    ));
                    out.main_fallback = true;
                }
            }
        }
    } else if !out.selected.is_empty() {
        out.main_index = Some(0);
    }

    out
}

fn normalize_sub_format(format: &str, url: &str) -> String {
    let f = format.trim().to_ascii_lowercase();
    if f == "ass" || f == "vtt" || f == "webvtt" {
        if f == "webvtt" {
            return "vtt".to_string();
        }
        return f;
    }
    let lower = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    if lower.ends_with(".ass") {
        "ass".to_string()
    } else if lower.ends_with(".vtt") {
        "vtt".to_string()
    } else if lower.ends_with(".srt") {
        "srt".to_string()
    } else if !f.is_empty() {
        f
    } else {
        "vtt".to_string()
    }
}

/// Process-wide mutex for complete playback/license sessions
/// (open playback -> manifest -> license -> release streams). Media downloads
/// of several episodes may overlap. This way even
/// engines called concurrently can never hold parallel streams.
fn session_gate() -> &'static Mutex<()> {
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
}

/// Output files that are being written by this process. Episodes that are
/// downloaded at the same time can render to the same name, and the archive
/// only knows finished ones.
struct OutputReservation(PathBuf);

impl OutputReservation {
    fn paths() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
        static PATHS: OnceLock<std::sync::Mutex<HashSet<PathBuf>>> = OnceLock::new();
        PATHS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn new(path: &Path) -> Option<Self> {
        Self::paths()
            .insert(path.to_path_buf())
            .then(|| Self(path.to_path_buf()))
    }
}

impl Drop for OutputReservation {
    fn drop(&mut self) {
        Self::paths().remove(&self.0);
    }
}

/// Download engine. Holds the client, Widevine device and options.
pub struct DownloadEngine {
    client: CrunchyrollClient,
    device: Device,
    opts: DownloadOptions,
    archive: Archive,
    bars: MultiProgress,
    /// A playback request is running whose stream is not known yet.
    opening_stream: AtomicBool,
    /// Series poster URL per series id (`None`: the series has none), fetched once per run.
    series_posters: tokio::sync::Mutex<std::collections::HashMap<String, Option<String>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpisodeOutcome {
    Downloaded,
    Skipped,
}

/// A media track that still has to be downloaded and decrypted.
struct TrackJob<'a> {
    key: String,
    bandwidth: u64,
    representation_id: &'a str,
    source: &'a TrackSource,
    path: PathBuf,
    keys: &'a [ContentKey],
    desc: String,
}

impl TrackJob<'_> {
    fn plan(&self, state: &StateStore) -> PlannedTrack {
        let fingerprint = self.source.stable_fingerprint(self.representation_id);
        let resumed = track_state(state, &self.key)
            .filter(|t| t.fingerprint == fingerprint)
            .unwrap_or_default();
        let (done, total) = match self.source {
            TrackSource::Segmented { segments, .. } => {
                (resumed.segments_done as u64, segments.len() as u64)
            }
            // The size is only known once the request is answered.
            TrackSource::SingleFile { .. } if resumed.complete => {
                (resumed.bytes_written, resumed.bytes_written)
            }
            TrackSource::SingleFile { .. } => (0, 0),
        };
        PlannedTrack {
            key: self.key.clone(),
            name: self.desc.clone(),
            bandwidth: self.bandwidth.max(1),
            done,
            total,
            bytes_done: resumed.bytes_written,
        }
    }
}

const VIDEO_KEY: &str = "video";

fn audio_key(index: usize) -> String {
    format!("audio-{index}")
}

/// Subtitle files that are fetched at the same time.
const PARALLEL_SUBTITLES: usize = 4;

/// A series run stops after this many failures in a row, since the cause is
/// then most likely not a single episode.
const MAX_CONSECUTIVE_FAILURES: usize = 3;

impl DownloadEngine {
    pub fn new(config: &Config, opts: DownloadOptions) -> Result<Self> {
        let client = CrunchyrollClient::from_config(config)?;
        let device = widevine::load_device(config)?;
        Self::with_client_and_device(client, device, opts)
    }

    pub fn with_client_and_device(
        client: CrunchyrollClient,
        device: Device,
        opts: DownloadOptions,
    ) -> Result<Self> {
        if !opts.ffmpeg.is_file() {
            return Err(CrdlError::Mux(format!(
                "FFmpeg was not found ({}). Installation on CachyOS/Arch: sudo pacman -S ffmpeg",
                opts.ffmpeg.display()
            )));
        }
        Ok(Self {
            client,
            device,
            archive: Archive::new(&opts.output_dir),
            bars: MultiProgress::new(),
            opening_stream: AtomicBool::new(false),
            series_posters: Default::default(),
            opts,
        })
    }

    /// Downloads a single episode directly using already-loaded metadata.
    /// Returns `Ok(true)` if downloaded, `Ok(false)` if skipped.
    pub async fn download_episode(&self, info: EpisodeInfo) -> Result<bool> {
        let outcome = self.download_episode_with_retry(info).await?;
        Ok(outcome == EpisodeOutcome::Downloaded)
    }

    pub fn client(&self) -> &CrunchyrollClient {
        &self.client
    }

    pub fn options(&self) -> &DownloadOptions {
        &self.opts
    }

    fn console_enabled(&self) -> bool {
        !self.opts.quiet && !self.opts.interactive_ui && self.opts.event_tx.is_none()
    }

    fn emit(&self, event: DownloadEvent) {
        if let Some(tx) = &self.opts.event_tx {
            let _ = tx.send(event);
        }
    }

    fn log(&self, message: impl Into<String>) {
        let message = message.into();
        self.emit(DownloadEvent::Log(message.clone()));
        if self.console_enabled() {
            self.bars.suspend(|| println!("{message}"));
        }
    }

    /// Like `log`, but stays visible on stderr with `--quiet`.
    fn log_error(&self, message: impl Into<String>) {
        let message = message.into();
        self.emit(DownloadEvent::Log(message.clone()));
        if !self.opts.interactive_ui && self.opts.event_tx.is_none() {
            self.bars.suspend(|| eprintln!("{message}"));
        }
    }

    fn verbose(&self, message: impl Into<String>) {
        if self.opts.verbose {
            self.log(message);
        }
    }

    fn emit_stage(&self, label: &str, stage: impl Into<String>) {
        let stage = stage.into();
        self.emit(DownloadEvent::Stage {
            label: label.to_string(),
            stage: stage.clone(),
        });
        self.verbose(format!("{label}: {stage}"));
    }

    fn emit_track_status(&self, key: &str, status: TrackStatus) {
        self.emit(DownloadEvent::TrackStatus {
            key: key.to_string(),
            status,
        });
    }

    fn preferred_audio_param(&self) -> String {
        self.opts
            .audio_langs
            .iter()
            .find(|l| !is_all_token(l))
            .cloned()
            .or_else(|| self.opts.main_audio_lang.clone())
            .unwrap_or_else(|| "ja-JP".to_string())
    }

    fn locale_param(&self) -> String {
        self.opts.metadata_lang.clone()
    }

    /// Processes a download URL (series or episode), strictly sequentially.
    pub async fn download_url(&self, url: &str, selection: &Selection) -> Result<()> {
        selection.validate()?;
        match parse_content_url(url)? {
            ContentRef::Episode(id) => {
                let info = self.fetch_episode_info_with_retry(&id, "Metadata").await?;
                self.download_episode_with_retry(info).await.map(|_| ())
            }
            ContentRef::Series(id) => self.download_series(&id, selection).await,
        }
    }

    async fn wait_cooldown(&self, label: &str, attempt: u32, wait: Duration, cause: &CrdlError) {
        if wait.is_zero() {
            self.emit(DownloadEvent::Cooldown {
                label: label.to_string(),
                remaining_secs: 0,
                attempt,
            });
            return;
        }
        let requested = cause
            .retry_after()
            .map(|ra| format!(", server asked for {}", format_duration(ra)))
            .unwrap_or_default();
        self.log(format!(
            "Rate/stream limit ({cause}{requested}). Waiting {} [{}] and retrying the same episode (attempt {}).",
            format_duration(wait),
            label,
            attempt + 1
        ));
        let mut remaining = wait;
        loop {
            let rem_secs = remaining.as_secs() + if remaining.subsec_nanos() > 0 { 1 } else { 0 };
            self.emit(DownloadEvent::Cooldown {
                label: label.to_string(),
                remaining_secs: rem_secs,
                attempt,
            });
            if remaining.is_zero() {
                break;
            }
            let step = remaining.min(Duration::from_secs(1));
            tokio::time::sleep(step).await;
            remaining = remaining.saturating_sub(step);
        }
    }

    async fn metadata_retry<T, F, Fut>(&self, label: &str, mut op: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>> + Send,
    {
        let mut retry = RateLimitRetry::default();
        loop {
            match op().await {
                Ok(value) => return Ok(value),
                Err(err) if err.is_rate_limit() => {
                    let Some(wait) =
                        retry.next_wait(self.opts.cooldown, self.opts.max_retries, &err)
                    else {
                        return Err(err);
                    };
                    self.wait_cooldown(label, retry.tries - 1, wait, &err).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn fetch_episode_info_with_retry(&self, id: &str, label: &str) -> Result<EpisodeInfo> {
        let preferred = self.preferred_audio_param();
        let locale = self.locale_param();
        let mut info = self
            .metadata_retry(label, || {
                let client = &self.client;
                let preferred = preferred.clone();
                let locale = locale.clone();
                let id = id.to_string();
                async move { client.episode_info(&id, &preferred, &locale).await }
            })
            .await?;
        if info.id.trim().is_empty() {
            info.id = id.to_string();
        }
        Ok(info)
    }

    async fn fetch_seasons_with_retry(&self, series_id: &str) -> Result<Vec<Season>> {
        let preferred = self.preferred_audio_param();
        let locale = self.locale_param();
        self.metadata_retry("Season metadata", || {
            let client = &self.client;
            let preferred = preferred.clone();
            let locale = locale.clone();
            let id = series_id.to_string();
            async move { client.seasons(&id, &preferred, &locale).await }
        })
        .await
    }

    async fn fetch_season_episodes_with_retry(&self, season_id: &str) -> Result<Vec<EpisodeInfo>> {
        let preferred = self.preferred_audio_param();
        let locale = self.locale_param();
        self.metadata_retry("Episode metadata", || {
            let client = &self.client;
            let preferred = preferred.clone();
            let locale = locale.clone();
            let id = season_id.to_string();
            async move { client.season_episodes(&id, &preferred, &locale).await }
        })
        .await
    }

    async fn enrich_episode_info(&self, info: &EpisodeInfo) -> Result<EpisodeInfo> {
        let needs_enrich = info.description.trim().is_empty()
            || info.versions.is_empty()
            || info.series_title.trim().is_empty()
            || info.season_number == 0
            || info.episode_number.is_zero()
            || info.id.trim().is_empty();
        if !needs_enrich || info.id.trim().is_empty() {
            if info.id.trim().is_empty() {
                return Err(CrdlError::Download(
                    "Episode metadata contains no episode ID".into(),
                ));
            }
            return Ok(info.clone());
        }
        let fetched = self
            .fetch_episode_info_with_retry(&info.id, "Episode metadata")
            .await?;
        Ok(merge_episode_info(fetched, info.clone()))
    }

    async fn download_series(&self, series_id: &str, selection: &Selection) -> Result<()> {
        let seasons_all = self.fetch_seasons_with_retry(series_id).await?;
        if seasons_all.is_empty() {
            return Err(CrdlError::Download(format!(
                "No seasons found for series {series_id}"
            )));
        }
        let seasons = select_seasons(seasons_all, selection, series_id)?;

        let mut delay_needed = false;
        let (mut downloaded, mut skipped) = (0usize, 0usize);
        let mut failed: Vec<(String, CrdlError)> = Vec::new();
        let mut consecutive_failures = 0usize;
        let mut abort = false;
        for season in seasons {
            let number = season.number();
            let mut episodes = match self.fetch_season_episodes_with_retry(&season.id).await {
                Ok(episodes) => episodes,
                Err(e) => {
                    self.log_error(format!("Error: could not load season {number}: {e}"));
                    abort = e.aborts_batch();
                    failed.push((format!("Season {number} ({})", season.title), e));
                    if abort {
                        break;
                    }
                    continue;
                }
            };
            for ep in &mut episodes {
                ep.fill_from_season(&season, series_id);
            }
            if let Some(ep_spec) = &selection.episode {
                episodes.retain(|e| ep_spec.matches(e.episode_number));
            }
            episodes.sort_by_key(|e| e.episode_number);
            if episodes.is_empty() {
                if let Some(ep_spec) = &selection.episode {
                    self.log(format!(
                        "Episode {ep_spec} was not found in season {number}."
                    ));
                } else {
                    self.log(format!("Season {number} contains no episodes, skipped."));
                }
                continue;
            }
            self.log(format!("Season {number}: {} episode(s)", episodes.len()));
            for ep in episodes {
                if delay_needed && !self.opts.download_delay.is_zero() {
                    self.log(format!(
                        "Waiting {} before the next episode ...",
                        format_duration(self.opts.download_delay)
                    ));
                    tokio::time::sleep(self.opts.download_delay).await;
                }
                let label = episode_label(&ep);
                match self.download_episode_with_retry(ep).await {
                    Ok(outcome) => {
                        consecutive_failures = 0;
                        delay_needed = outcome == EpisodeOutcome::Downloaded;
                        match outcome {
                            EpisodeOutcome::Downloaded => downloaded += 1,
                            EpisodeOutcome::Skipped => skipped += 1,
                        }
                    }
                    Err(e) => {
                        self.log_error(format!("Error: {label}: {e}"));
                        consecutive_failures += 1;
                        delay_needed = true;
                        abort =
                            e.aborts_batch() || consecutive_failures >= MAX_CONSECUTIVE_FAILURES;
                        failed.push((label, e));
                    }
                }
                if abort {
                    break;
                }
            }
            if abort {
                break;
            }
        }

        if downloaded + skipped + failed.len() == 0 {
            return Err(CrdlError::Download(format!(
                "No matching episodes found for series {series_id}"
            )));
        }
        self.log(format!(
            "Summary: {downloaded} downloaded, {skipped} skipped, {} failed",
            failed.len()
        ));
        if failed.is_empty() {
            return Ok(());
        }
        for (label, error) in &failed {
            self.log_error(format!("  Failed: {label}: {error}"));
        }
        if abort {
            self.log("Stopped early; the remaining episodes were not attempted.");
        }
        let count = failed.len();
        match failed.pop() {
            Some((_, error)) if abort && error.aborts_batch() => Err(error),
            _ => Err(CrdlError::Incomplete(format!(
                "{count} download(s) failed; run the same command again to retry them"
            ))),
        }
    }

    fn render_output(&self, info: &EpisodeInfo) -> Result<PathBuf> {
        let rendered = render_output_template(
            &self.opts.output_template,
            &OutputMeta {
                series: &info.series_title,
                season: info.season_number,
                season_title: if self.opts.clean_season_titles {
                    clean_season_title(&info.season_title)
                } else {
                    &info.season_title
                },
                episode: info.episode_number,
                title: &info.title,
                series_id: &info.series_id,
                season_id: &info.season_id,
                episode_id: &info.id,
                quality: &self.opts.video_quality,
                filename_chars: self.opts.filename_chars,
            },
        )?;
        let path = PathBuf::from(rendered);
        if path.is_absolute() {
            Ok(path)
        } else {
            Ok(self.opts.output_dir.join(path))
        }
    }

    fn should_skip(&self, output: &Path) -> bool {
        self.opts.resume && !self.opts.overwrite && is_non_empty_file(output)
    }

    fn work_root(&self) -> PathBuf {
        self.opts.output_dir.join(".crdl-rs-work")
    }

    fn work_dir_for(&self, episode_id: &str) -> PathBuf {
        self.work_root().join(sanitize_component(episode_id))
    }

    /// Looks for an already downloaded file of the episode.
    fn find_existing(&self, info: &EpisodeInfo, ids: &[String]) -> Option<PathBuf> {
        if !self.opts.resume || self.opts.overwrite {
            return None;
        }
        let entry = match self.archive.find(ids) {
            Ok(entry) => entry?,
            Err(e) => {
                self.log(format!("Warning: {e}"));
                return None;
            }
        };
        let missing = self.missing_audio(info, &entry);
        if !missing.is_empty() {
            self.log(format!(
                "Note: the existing file lacks the requested audio {}; use --overwrite to download it again.",
                missing.join(", ")
            ));
        }
        Some(self.archive.resolve(&entry))
    }

    fn missing_audio(&self, info: &EpisodeInfo, entry: &ArchiveEntry) -> Vec<String> {
        if entry.audio.is_empty() {
            return Vec::new();
        }
        let all = contains_all(&self.opts.audio_langs);
        info.available_audio_locales(None)
            .into_iter()
            .filter(|l| all || self.opts.audio_langs.iter().any(|w| same_locale(w, l)))
            .filter(|l| {
                !entry
                    .audio
                    .iter()
                    .chain(&entry.other_cuts)
                    .any(|a| same_locale(a, l))
            })
            .collect()
    }

    fn record(&self, entry: ArchiveEntry) {
        if let Err(e) = self.archive.record(entry) {
            self.log(format!("Warning: could not update the archive: {e}"));
        }
    }

    async fn download_episode_with_retry(&self, info: EpisodeInfo) -> Result<EpisodeOutcome> {
        let info = self.enrich_episode_info(&info).await?;
        let label = episode_label(&info);
        let ids = info.all_ids();

        let mut output = self.render_output(&info)?;
        let mut existing = self.find_existing(&info, &ids);
        // Reserved before asking the archive: once the reservation of another
        // episode is gone, its file has been recorded.
        let mut reservation = OutputReservation::new(&output);
        if existing.is_none() {
            // Two episodes can render to the same name; never treat the file of
            // another episode as this one.
            if reservation.is_none()
                || self
                    .archive
                    .is_taken_by_other(&output, &ids)
                    .unwrap_or(false)
            {
                output = with_id_suffix(&output, &info.id);
                reservation = OutputReservation::new(&output);
            }
            if self.should_skip(&output) {
                self.record(ArchiveEntry {
                    ids: ids.clone(),
                    path: output.clone(),
                    ..Default::default()
                });
                existing = Some(output.clone());
            }
        }
        if let Some(path) = existing {
            self.log(format!(
                "{label}: already exists ({}), skipped.",
                path.display()
            ));
            self.emit(DownloadEvent::EpisodeFinished {
                label,
                output: path.display().to_string(),
                skipped: true,
                missing_fonts: Vec::new(),
            });
            return Ok(EpisodeOutcome::Skipped);
        }

        self.emit(DownloadEvent::EpisodeStarted {
            label: label.clone(),
            title: info.title.clone(),
            season: info.season_number,
            episode: info.episode_number,
        });

        let work_dir = self.work_dir_for(&info.id);
        if (!self.opts.resume || self.opts.overwrite) && work_dir.exists() {
            let _ = std::fs::remove_dir_all(&work_dir);
        }
        std::fs::create_dir_all(&work_dir).map_err(|e| {
            CrdlError::Download(format!(
                "Could not create working directory {}: {e}",
                work_dir.display()
            ))
        })?;
        let state = load_state(&work_dir, &info.id).unwrap_or_else(|e| {
            self.log(format!(
                "Warning: resume state in {} is unreadable ({e}); starting over.",
                work_dir.display()
            ));
            ResumeState::for_episode(&info.id)
        });
        let state = StateStore::new(state);

        let _reservation = reservation;
        let mut retry = RateLimitRetry::default();
        let mut prepared = PreparedEpisode::default();
        loop {
            if prepared.gate.is_none() && !prepared.complete {
                prepared.gate = Some(self.enter_session_gate(&label).await?);
            }
            let opened_before = prepared.opened();
            let mut streams: Vec<ActiveStream> = Vec::new();
            let result = {
                let result = tokio::select! {
                    result = self.download_episode_once(
                        &info, &output, &work_dir, &state, &mut prepared, &mut streams, &label,
                    ) => result,
                    () = self.cancelled_with_known_streams() => Err(CrdlError::Cancelled),
                };
                if result.is_err() {
                    // Persist any segments completed since the last periodic flush.
                    let _ = flush_state(&work_dir, &state).await;
                }
                // Always release streams before the session gate is dropped.
                self.release_streams(&mut streams).await;
                result
            };
            match result {
                Ok(entry) => {
                    let missing_fonts = entry.missing_fonts.clone();
                    self.record(ArchiveEntry { ids, ..entry });
                    if let Err(e) = std::fs::remove_dir_all(&work_dir) {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            self.verbose(format!(
                                "Could not remove working directory {}: {e}",
                                work_dir.display()
                            ));
                        }
                    }
                    self.log(format!("Done: {label} -> {}", output.display()));
                    self.emit(DownloadEvent::EpisodeFinished {
                        label,
                        output: output.display().to_string(),
                        skipped: false,
                        missing_fonts,
                    });
                    return Ok(EpisodeOutcome::Downloaded);
                }
                Err(err) if err.is_rate_limit() => {
                    if prepared.opened() > opened_before {
                        // The previous wait helped, so this is a new limit.
                        retry = RateLimitRetry::default();
                    }
                    let Some(wait) =
                        retry.next_wait(self.opts.cooldown, self.opts.max_retries, &err)
                    else {
                        self.log(format!(
                            "{label}: rate/stream limit persisted after {} attempts: {err}",
                            retry.tries + 1
                        ));
                        self.emit(DownloadEvent::EpisodeFailed {
                            label,
                            error: err.to_string(),
                        });
                        return Err(err);
                    };
                    tokio::select! {
                        () = self.wait_cooldown(&label, retry.tries - 1, wait, &err) => {}
                        () = self.cancelled() => return Err(CrdlError::Cancelled),
                    }
                }
                Err(CrdlError::Download(cause)) if opened_before > 0 => {
                    // The media URLs from before the cooldown may have expired.
                    self.log(format!(
                        "{label}: {cause}. Opening playback again, since the links may have expired."
                    ));
                    prepared = PreparedEpisode::default();
                }
                Err(err) => {
                    self.emit(DownloadEvent::EpisodeFailed {
                        label,
                        error: err.to_string(),
                    });
                    return Err(err);
                }
            }
        }
    }

    /// Waits until no other episode has playback sessions open.
    async fn enter_session_gate(&self, label: &str) -> Result<MutexGuard<'static, ()>> {
        if let Ok(guard) = session_gate().try_lock() {
            return Ok(guard);
        }
        self.emit_stage(label, "Waiting for another episode to finish preparing");
        tokio::select! {
            guard = session_gate().lock() => Ok(guard),
            () = self.cancelled() => {
                let err = CrdlError::Cancelled;
                self.emit(DownloadEvent::EpisodeFailed {
                    label: label.to_string(),
                    error: err.to_string(),
                });
                Err(err)
            }
        }
    }

    async fn save_debug_manifest(
        &self,
        info: &EpisodeInfo,
        content_id: &str,
        manifest_text: &str,
    ) -> Result<()> {
        let dir = self.opts.output_dir.join(".crdl-rs-debug");
        tokio::fs::create_dir_all(&dir).await.map_err(|e| {
            CrdlError::Download(format!(
                "Could not create debug manifest directory {}: {e}",
                dir.display()
            ))
        })?;
        let path = dir.join(format!(
            "{}_{}_manifest.mpd",
            sanitize_component(&info.id),
            sanitize_component(content_id)
        ));
        tokio::fs::write(&path, manifest_text).await.map_err(|e| {
            CrdlError::Download(format!(
                "Could not write debug manifest {}: {e}",
                path.display()
            ))
        })?;
        self.log(format!("Debug manifest saved: {}", path.display()));
        self.verbose(format!(
            "Manifest content for {content_id}:
{manifest_text}"
        ));
        Ok(())
    }

    /// Completes once cancellation is requested; never without a cancel channel.
    async fn cancelled(&self) {
        if let Some(mut cancel) = self.opts.cancel.clone() {
            if cancel.wait_for(|cancelled| *cancelled).await.is_ok() {
                return;
            }
        }
        std::future::pending().await
    }

    /// Like `cancelled`, but lets a stream that is just being opened finish.
    /// Without its token it could not be released.
    async fn cancelled_with_known_streams(&self) {
        self.cancelled().await;
        while self.opening_stream.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn release_streams(&self, streams: &mut Vec<ActiveStream>) {
        while !streams.is_empty() {
            let stream = streams.remove(0);
            self.emit_stage("Stream", format!("Releasing stream {}", stream.content_id));
            match self
                .client
                .delete_stream(&stream.content_id, &stream.token)
                .await
            {
                Ok(()) => self.verbose(format!("Playback stream {} released.", stream.content_id)),
                Err(e) => self.log(format!(
                    "Warning: could not release stream {}: {e}",
                    stream.content_id
                )),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_episode_once(
        &self,
        info: &EpisodeInfo,
        output: &Path,
        work_dir: &Path,
        state: &StateStore,
        prepared: &mut PreparedEpisode,
        streams: &mut Vec<ActiveStream>,
        label: &str,
    ) -> Result<ArchiveEntry> {
        let audio_versions = info.audio_versions(Some(&info.id));
        if audio_versions.is_empty() {
            return Err(CrdlError::Download(format!(
                "{label}: no audio versions found in the metadata"
            )));
        }
        let available_audio = canonical_available(audio_versions.iter().map(|(l, _)| l.clone()));
        let audio_selection = resolve_track_selection(
            &available_audio,
            &self.opts.audio_langs,
            self.opts.main_audio_lang.as_deref(),
            "Audio",
            "ja-JP",
            true,
        );
        for w in &audio_selection.warnings {
            self.log(format!("Warning: {w}"));
        }
        for n in &audio_selection.notes {
            self.log(n);
        }
        if audio_selection.selected.is_empty() {
            return Err(CrdlError::Download(format!(
                "{label}: no usable audio track selected"
            )));
        }

        let content_id_for = |locale: &str| -> Option<String> {
            audio_versions
                .iter()
                .find(|(l, _)| same_locale(l, locale))
                .map(|(_, id)| id.clone())
        };

        // Opening the playback sessions one after another takes a while, so
        // announce every track before the first one is opened.
        let planned = |key: String, name: String| PlannedTrack {
            key,
            name,
            bandwidth: 0,
            done: 0,
            total: 0,
            bytes_done: 0,
        };
        let mut tracks = vec![planned(VIDEO_KEY.into(), "Video".into())];
        for (i, locale) in audio_selection.selected.iter().enumerate() {
            tracks.push(planned(audio_key(i), format!("Audio {locale}")));
        }
        self.emit(DownloadEvent::TracksPlanned { tracks });

        let already_opened = prepared.sessions.len();
        if already_opened > 0 {
            self.log(format!(
                "{label}: {already_opened} of {} audio version(s) are already prepared.",
                audio_selection.selected.len()
            ));
        }
        for (idx, locale) in audio_selection
            .selected
            .iter()
            .enumerate()
            .skip(already_opened)
        {
            let content_id = content_id_for(locale).ok_or_else(|| {
                CrdlError::Download(format!("No content ID found for audio language '{locale}'"))
            })?;
            self.emit_track_status(&audio_key(idx), TrackStatus::Preparing);
            if idx == 0 {
                self.emit_track_status(VIDEO_KEY, TrackStatus::Preparing);
            }
            self.emit_stage(
                label,
                format!("Opening playback for {locale} ({content_id})"),
            );
            self.verbose(format!(
                "{label}: opening playback {content_id} for {locale}"
            ));
            self.opening_stream.store(true, Ordering::Relaxed);
            let playback = self.client.playback(&content_id).await;
            if let Ok(playback) = &playback {
                streams.push(ActiveStream {
                    content_id: content_id.clone(),
                    token: playback.token.clone(),
                });
            }
            self.opening_stream.store(false, Ordering::Relaxed);
            let playback = playback?;
            let manifest_bytes = self.client.get_manifest(&playback.url).await?;
            let manifest_text = String::from_utf8(manifest_bytes).map_err(|e| {
                CrdlError::Download(format!("Manifest from {} is not UTF-8: {e}", playback.url))
            })?;
            if self.opts.debug_manifest {
                self.save_debug_manifest(info, &content_id, &manifest_text)
                    .await?;
            }
            let mpd = Mpd::parse(&manifest_text, &playback.url)?;
            let audio_track = mpd.select_audio_track(&self.opts.audio_quality)?;
            let video_track = if idx == 0 {
                Some(mpd.select_video_track_with_codec(
                    &self.opts.video_quality,
                    self.opts.video_codec,
                )?)
            } else {
                // Only needed if this version turns out to be cut differently.
                mpd.select_video_track_with_codec(&self.opts.video_quality, self.opts.video_codec)
                    .ok()
            };
            let pssh_payload = mpd.widevine_pssh_payload().ok_or_else(|| {
                CrdlError::Download(format!(
                    "Manifest {} contains no Widevine PSSH (ContentProtection)",
                    playback.url
                ))
            })?;
            let (challenge, ctx) = self.device.challenge(&pssh_payload)?;
            self.emit_stage(label, format!("Fetching Widevine license for {locale}"));
            let license_bytes = self
                .client
                .license(&content_id, &playback.token, &challenge)
                .await?;
            let all_keys = self.device.parse_license(&ctx, &license_bytes)?;
            let keys = content_keys(&all_keys);
            if keys.is_empty() {
                return Err(CrdlError::Widevine(format!(
                    "License for {locale} contains no content keys"
                )));
            }
            self.verbose(format!(
                "{label}: license for {locale} contains {} content key(s)",
                keys.len()
            ));
            let mut subtitles = CollectedSubtitles::default();
            subtitles.merge(&playback, locale);
            prepared.subtitles.push((Some(idx), subtitles));
            // Strictly sequential playback sessions: release the stream right
            // after extracting manifest/license/subtitles, before the next
            // language is opened.
            self.release_streams(streams).await;
            prepared.sessions.push(VersionSession {
                locale: locale.clone(),
                content_id,
                keys,
                audio_track,
                video_track,
            });
            self.emit_track_status(&audio_key(idx), TrackStatus::Waiting);
            if idx == 0 {
                self.emit_track_status(VIDEO_KEY, TrackStatus::Waiting);
            }
        }

        // For subtitles/CC with ALL, all dubs that were not selected are also
        // opened sequentially to merge their subtitles/CC. Each session is
        // closed again immediately.
        if contains_all(&self.opts.subs_langs) || contains_all(&self.opts.cc_langs) {
            let mut seen_extra: Vec<String> = prepared
                .sessions
                .iter()
                .map(|s| s.content_id.to_ascii_lowercase())
                .chain(prepared.extra_ids.iter().cloned())
                .collect();
            let extra_versions = canonical_available(audio_versions.iter().map(|(l, _)| l.clone()));
            for locale in extra_versions {
                let Some(cid) = content_id_for(&locale) else {
                    continue;
                };
                let key = cid.to_ascii_lowercase();
                if seen_extra.contains(&key) {
                    continue;
                }
                seen_extra.push(key.clone());
                self.opening_stream.store(true, Ordering::Relaxed);
                let playback = self.client.playback(&cid).await;
                if let Ok(playback) = &playback {
                    streams.push(ActiveStream {
                        content_id: cid.clone(),
                        token: playback.token.clone(),
                    });
                }
                self.opening_stream.store(false, Ordering::Relaxed);
                match playback {
                    Ok(playback) => {
                        let mut subtitles = CollectedSubtitles::default();
                        subtitles.merge(&playback, &locale);
                        prepared.subtitles.push((None, subtitles));
                        prepared.extra_ids.push(key);
                        self.verbose(format!(
                            "{label}: opened additional version {locale} ({cid}) for subtitles/CC"
                        ));
                        self.release_streams(streams).await;
                    }
                    Err(e) if e.is_rate_limit() => return Err(e),
                    Err(e) => self.log(format!(
                        "Warning: additional version {locale} ({cid}) is not available for subtitles/CC: {e}"
                    )),
                }
            }
        }

        // All playback sessions are closed, so the next episode may open its own
        // while this one downloads.
        prepared.complete = true;
        prepared.gate = None;

        let sessions = &prepared.sessions;
        let first = sessions
            .first()
            .ok_or_else(|| CrdlError::Download(format!("{label}: no video track selected")))?;
        let video_track = first.video_track.as_ref().ok_or_else(|| {
            CrdlError::Download(format!(
                "{label}: manifest contains no video Representation"
            ))
        })?;
        let video_path = work_dir.join("video.mp4");
        let mut jobs = vec![TrackJob {
            key: VIDEO_KEY.into(),
            bandwidth: video_track.bandwidth,
            representation_id: &video_track.representation_id,
            source: &video_track.source,
            path: video_path.clone(),
            keys: &first.keys,
            desc: format!("Video {} ({})", video_track.label, first.locale),
        }];
        let mut audio_inputs: Vec<AudioInput> = Vec::new();
        for (i, session) in sessions.iter().enumerate() {
            let path = work_dir.join(format!(
                "audio_{}_{}.m4a",
                i,
                sanitize_component(&session.locale)
            ));
            jobs.push(TrackJob {
                key: audio_key(i),
                bandwidth: session.audio_track.bandwidth,
                representation_id: &session.audio_track.representation_id,
                source: &session.audio_track.source,
                path: path.clone(),
                keys: &session.keys,
                desc: format!("Audio {} ({})", session.locale, session.audio_track.label),
            });
            audio_inputs.push(AudioInput {
                path,
                locale: session.locale.clone(),
                is_main: i == 0,
            });
        }
        self.download_tracks(&jobs, work_dir, state, label).await?;

        let mut groups = self.group_by_cut(label, &audio_inputs).await.into_iter();
        let main_group = groups.next().unwrap_or_default();
        let locales = |group: &[usize]| -> Vec<String> {
            group.iter().map(|&i| sessions[i].locale.clone()).collect()
        };
        let subtitles_of = |group: &[usize], extra: bool| {
            CollectedSubtitles::join(prepared.subtitles.iter().filter_map(|(session, subs)| {
                session
                    .map_or(extra, |i| group.contains(&i))
                    .then_some(subs)
            }))
        };
        let mut other_cuts: Vec<String> = Vec::new();
        let mut others: Vec<(OutputFile, Vec<String>)> = Vec::new();
        for group in groups {
            let cut = locales(&group).join(", ");
            other_cuts.extend(locales(&group));
            if self.opts.different_cuts == DifferentCuts::Skip {
                self.log(format!(
                    "Warning: {label}: the {cut} version is cut differently, so its sound does not fit this picture. Left out (different_cuts = \"skip\")."
                ));
                continue;
            }
            let session = &sessions[group[0]];
            let path = with_id_suffix(output, &cut);
            if self.should_skip(&path) {
                self.log(format!(
                    "{label}: the {cut} version is cut differently and already exists ({}), skipped.",
                    path.display()
                ));
                continue;
            }
            let Some(track) = session.video_track.as_ref() else {
                self.log(format!(
                    "Warning: {label}: the {cut} version is cut differently, but has no matching video. Left out."
                ));
                continue;
            };
            self.log(format!(
                "{label}: the {cut} version is cut differently, so its sound does not fit this picture. Saving it with its own picture as {}",
                path.display()
            ));
            let number = others.len() + 1;
            let video = work_dir.join(format!(
                "video_{number}_{}.mp4",
                sanitize_component(&session.locale)
            ));
            jobs.push(TrackJob {
                key: format!("{VIDEO_KEY}-{number}"),
                bandwidth: track.bandwidth,
                representation_id: &track.representation_id,
                source: &track.source,
                path: video.clone(),
                keys: &session.keys,
                desc: format!("Video {} ({})", track.label, session.locale),
            });
            let mut audios: Vec<AudioInput> =
                group.iter().map(|&i| audio_inputs[i].clone()).collect();
            audios[0].is_main = true;
            others.push((
                OutputFile {
                    label: format!("{label} [{cut}]"),
                    path,
                    content_id: session.content_id.clone(),
                    dir: work_dir.join(format!("version_{number}")),
                    video,
                    audios,
                    subtitles: subtitles_of(&group, false),
                    cut,
                },
                group
                    .iter()
                    .map(|&i| sessions[i].content_id.clone())
                    .collect(),
            ));
        }
        if !others.is_empty() {
            self.download_tracks(&jobs, work_dir, state, label).await?;
        }

        // Poster as `cover`, the episode still as `cover_land`; without a poster the
        // still is the cover, as before.
        let (cover, cover_land) = if self.opts.embed_cover {
            let poster = match self.series_poster_url(&info.series_id, label).await {
                Some(url) => {
                    self.fetch_image(&url, work_dir, "poster", "Series poster")
                        .await
                }
                None => None,
            };
            let still = if info.thumbnail_url.trim().is_empty() {
                None
            } else {
                self.fetch_image(&info.thumbnail_url, work_dir, "still", "Cover art")
                    .await
            };
            match poster {
                Some(poster) => (Some(poster), still),
                None => (still, None),
            }
        } else {
            (None, None)
        };

        // The other versions first: once the episode itself is recorded, it is skipped
        // next time.
        for (file, ids) in others {
            let (label, path) = (file.label.clone(), file.path.clone());
            match self.write_mkv(info, file, &cover, &cover_land).await {
                Ok(entry) => {
                    self.log(format!("Done: {label} -> {}", path.display()));
                    self.record(ArchiveEntry {
                        ids,
                        is_other_cut: true,
                        ..entry
                    });
                }
                Err(e) if e.is_rate_limit() || matches!(e, CrdlError::Cancelled) => return Err(e),
                Err(e) => self.log(format!("Warning: could not save {label}: {e}")),
            }
        }
        let file = OutputFile {
            label: label.to_string(),
            path: output.to_path_buf(),
            cut: String::new(),
            content_id: info.id.clone(),
            dir: work_dir.to_path_buf(),
            video: video_path,
            audios: main_group
                .iter()
                .map(|&i| audio_inputs[i].clone())
                .collect(),
            subtitles: subtitles_of(&main_group, true),
        };
        let entry = self.write_mkv(info, file, &cover, &cover_land).await?;
        Ok(ArchiveEntry {
            other_cuts,
            ..entry
        })
    }

    /// Downloads and decrypts the tracks at the same time. Finished ones are only
    /// checked.
    async fn download_tracks(
        &self,
        jobs: &[TrackJob<'_>],
        work_dir: &Path,
        state: &StateStore,
        label: &str,
    ) -> Result<()> {
        self.emit(DownloadEvent::TracksPlanned {
            tracks: jobs.iter().map(|job| job.plan(state)).collect(),
        });
        self.emit_stage(label, format!("Loading {} media tracks", jobs.len()));
        let downloads: Vec<_> = jobs
            .iter()
            .map(|job| async move {
                self.emit_track_status(&job.key, TrackStatus::Downloading);
                let result = self
                    .fetch_and_decrypt_track(job, work_dir, state, label)
                    .await;
                let status = if result.is_ok() {
                    TrackStatus::Done
                } else {
                    TrackStatus::Waiting
                };
                self.emit_track_status(&job.key, status);
                result
            })
            .collect();
        // Let the other tracks finish if one fails; the retry then resumes with
        // only the missing ones.
        let errors: Vec<CrdlError> = stream::iter(downloads)
            .buffer_unordered(self.opts.parallel_tracks.clamp(1, 8))
            .filter_map(|result| async move { result.err() })
            .collect()
            .await;
        if let Some(error) = errors.into_iter().reduce(|first, next| {
            if first.is_rate_limit() {
                first
            } else if next.is_rate_limit() {
                next
            } else {
                first
            }
        }) {
            return Err(error);
        }
        Ok(())
    }

    /// Groups the audio tracks by the version whose picture they fit. The first
    /// group belongs to the main audio language.
    async fn group_by_cut(&self, label: &str, audios: &[AudioInput]) -> Vec<Vec<usize>> {
        let mut groups = vec![vec![0]];
        if audios.len() < 2 {
            return groups;
        }
        let mut lengths = Vec::with_capacity(audios.len());
        for audio in audios {
            lengths.push(mux::media_duration_ms(&self.opts.ffmpeg, &audio.path).await);
        }
        let same_length = |a: usize, b: usize| match (lengths[a], lengths[b]) {
            (Some(a), Some(b)) => a.abs_diff(b) <= cuts::SAME_LENGTH_MS,
            _ => true,
        };
        for i in 1..audios.len() {
            if same_length(0, i) {
                groups[0].push(i);
                continue;
            }
            // Some dubs are only longer at the end, e.g. for their own credits.
            self.emit_stage(
                label,
                format!("Comparing the sound of {}", audios[i].locale),
            );
            let comparison =
                cuts::compare_files(&self.opts.ffmpeg, &audios[0].path, &audios[i].path).await;
            self.verbose(format!(
                "{label}: {} is {:?} ms long, {} {:?} ms: {comparison:?}",
                audios[i].locale, lengths[i], audios[0].locale, lengths[0]
            ));
            if comparison == Some(Comparison::InStep) {
                groups[0].push(i);
            } else if let Some(group) = groups[1..].iter_mut().find(|g| same_length(g[0], i)) {
                group.push(i);
            } else {
                groups.push(vec![i]);
            }
        }
        groups
    }

    /// Adds subtitles, chapters and fonts and writes the MKV.
    async fn write_mkv(
        &self,
        info: &EpisodeInfo,
        file: OutputFile,
        cover: &Option<PathBuf>,
        cover_land: &Option<PathBuf>,
    ) -> Result<ArchiveEntry> {
        let label = file.label.as_str();
        let output = file.path.as_path();
        let work_dir = file.dir.as_path();
        tokio::fs::create_dir_all(work_dir).await?;
        let (subtitles, forced_subtitles, captions) = file.subtitles.resolve();

        let available_sub_locales: Vec<String> = subtitles.keys().cloned().collect();
        let sub_selection = resolve_track_selection(
            &available_sub_locales,
            &self.opts.subs_langs,
            self.opts.main_subs_lang.as_deref(),
            "Subtitles",
            "en-US",
            self.opts.main_subs_lang.is_some(),
        );
        for w in &sub_selection.warnings {
            self.log(format!("Warning: {w}"));
        }
        for n in &sub_selection.notes {
            self.log(n);
        }

        let mut sub_inputs = self
            .fetch_subtitles(
                label,
                work_dir,
                &sub_selection.selected,
                &subtitles,
                &forced_subtitles,
                false,
            )
            .await?;

        let available_cc: Vec<String> = captions.keys().cloned().collect();
        let cc_selection = resolve_track_selection(
            &available_cc,
            &self.opts.cc_langs,
            None,
            "CC",
            "en-US",
            false,
        );
        for w in &cc_selection.warnings {
            self.log(format!("Warning: {w}"));
        }
        for n in &cc_selection.notes {
            self.log(n);
        }
        let no_forced = BTreeMap::new();
        sub_inputs.extend(
            self.fetch_subtitles(
                label,
                work_dir,
                &cc_selection.selected,
                &captions,
                &no_forced,
                true,
            )
            .await?,
        );

        let chapters: Vec<mux::Chapter> = if self.opts.embed_chapters {
            match self.client.skip_events(&file.content_id).await {
                Ok(skips) => {
                    if !skips.is_empty() {
                        self.verbose(format!(
                            "{label}: loaded {} skip-event chapter(s)",
                            skips.len()
                        ));
                    }
                    skips
                        .into_iter()
                        .map(|s| mux::Chapter {
                            title: s.title,
                            start_ms: s.start_ms,
                            end_ms: s.end_ms,
                        })
                        .collect()
                }
                Err(e) => {
                    self.verbose(format!("{label}: skip-events unavailable: {e}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        self.trim_subtitles(label, &file.video, &sub_inputs).await;

        let mut attachments = self.opts.attachments.clone();
        let mut missing_fonts: Vec<String> = Vec::new();
        if self.opts.auto_fonts {
            let mut all_font_names: Vec<String> = Vec::new();
            let mut all_faces: Vec<crate::fontfaces::FaceRequest> = Vec::new();
            for sub in &sub_inputs {
                if sub.format.eq_ignore_ascii_case("ass") {
                    match tokio::fs::read(&sub.path).await {
                        Ok(bytes) => {
                            all_font_names.extend(mux::extract_ass_fonts(&bytes));
                            all_faces.extend(crate::fontfaces::extract_ass_font_faces(&bytes));
                        }
                        Err(e) => {
                            self.log(format!(
                                "Warning: could not read subtitle {} for auto-fonts: {e}",
                                sub.path.display()
                            ));
                        }
                    }
                }
            }
            if !all_font_names.is_empty() {
                let cache_dir = fonts::font_cache_dir();
                // Uploaded attachments count as available fonts, too.
                let search_dirs =
                    crate::fontfix::font_search_dirs(&self.opts.font_dirs, &self.opts.attachments);
                let mut res = fonts::resolve_ass_fonts(
                    self.client.http(),
                    self.client.base_url(),
                    &all_font_names,
                    &all_faces,
                    &search_dirs,
                    &cache_dir,
                )
                .await;
                let mut attached_count = 0usize;
                for font_path in res.attached.iter().cloned() {
                    if !attachments.contains(&font_path) {
                        attachments.push(font_path);
                        attached_count += 1;
                    }
                }
                if !res.downloaded.is_empty() {
                    self.log(format!(
                        "{label}: auto-downloaded and cached ASS font(s): {}",
                        res.downloaded.join(", ")
                    ));
                }
                if !res.fallbacks.is_empty() {
                    let pairs: Vec<String> = res
                        .fallbacks
                        .iter()
                        .map(|(req, sub)| format!("{req} -> {sub}"))
                        .collect();
                    self.log(format!(
                        "{label}: using metric-compatible fallback font(s): {}",
                        pairs.join(", ")
                    ));
                }
                if attached_count > 0 {
                    self.log(format!(
                        "{label}: auto-attached {attached_count} font file(s) for ASS subtitles."
                    ));
                }
                // Names one typo away from a font that will be in the MKV
                // ("Trebuchet MS Bo9ld") are corrected in the subtitles.
                if !res.missing.is_empty() {
                    let available: Vec<crate::fontfaces::SfntFace> = attachments
                        .iter()
                        .flat_map(|p| crate::fontfaces::read_sfnt_faces(p))
                        .collect();
                    let fixes = crate::fonttypos::typo_fixes(
                        &res.missing,
                        &crate::fonttypos::display_names(&available),
                    );
                    if !fixes.is_empty() {
                        let mut rewritten = 0usize;
                        for sub in sub_inputs
                            .iter()
                            .filter(|s| s.format.eq_ignore_ascii_case("ass"))
                        {
                            let Ok(bytes) = tokio::fs::read(&sub.path).await else {
                                continue;
                            };
                            if let Some(new) = crate::fonttypos::rewrite_ass_fonts(&bytes, &fixes) {
                                if tokio::fs::write(&sub.path, new).await.is_ok() {
                                    rewritten += 1;
                                }
                            }
                        }
                        if rewritten > 0 {
                            let pairs: Vec<String> = fixes
                                .iter()
                                .map(|(from, to)| format!("\"{from}\" -> \"{to}\""))
                                .collect();
                            self.log(format!(
                                "{label}: corrected font name typo(s) in {rewritten} subtitle track(s): {}",
                                pairs.join(", ")
                            ));
                            res.missing
                                .retain(|m| !fixes.iter().any(|(from, _)| from == m));
                        }
                    }
                }
                if !res.missing.is_empty() {
                    self.log(format!(
                        "Warning: {label}: ASS font(s) could not be found locally or downloaded: {}. Place .ttf/.otf files in {} or upload them under Settings -> MKV Attachments, then use \"Retry fonts\" in the Library to add them without downloading again.",
                        res.missing.join(", "),
                        cache_dir.display()
                    ));
                }
                let describe = |kind: crate::fontfaces::GapKind| -> Vec<String> {
                    res.face_gaps
                        .iter()
                        .filter(|g| g.kind == kind)
                        .map(|g| g.request.to_string())
                        .collect()
                };
                let wrong_weight = describe(crate::fontfaces::GapKind::WrongWeight);
                if !wrong_weight.is_empty() {
                    self.log(format!(
                        "Warning: {label}: font face(s) missing: {}. Only heavier faces of these families are available, so this text would be shown too bold. Add the missing face files, then use \"Retry fonts\" in the Library.",
                        wrong_weight.join(", ")
                    ));
                }
                let synthesized = describe(crate::fontfaces::GapKind::Synthesized);
                if !synthesized.is_empty() {
                    self.log(format!(
                        "{label}: no exact font file for {}; players will synthesise bold/italic from the available face.",
                        synthesized.join(", ")
                    ));
                }
                missing_fonts = fonts::not_original(&res);
            }
        }

        let mux_req = MuxRequest {
            video: file.video,
            audios: file.audios,
            subtitles: sub_inputs,
            output: output.to_path_buf(),
            metadata: EpisodeMetadata {
                series_title: info.series_title.clone(),
                series_id: info.series_id.clone(),
                season_id: info.season_id.clone(),
                episode_id: file.content_id,
                title: if file.cut.is_empty() {
                    info.title.clone()
                } else {
                    format!("{} [{}]", info.title, file.cut)
                },
                description: info.description.clone(),
                season_number: info.season_number,
                episode_number: info.episode_number,
                air_date: info.air_date.clone(),
                cut: file.cut,
            },
            attachments,
            track_name_lang: self.opts.track_name_lang,
            ffmpeg: self.opts.ffmpeg.clone(),
        };
        self.emit_stage(label, "Muxing MKV");
        self.log(format!(
            "Muxing {label}: audio [{}], subtitles [{}] -> {}",
            mux_req
                .audios
                .iter()
                .map(|a| a.locale.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            mux_req
                .subtitles
                .iter()
                .map(|s| if s.is_cc {
                    format!("{} [CC]", s.locale)
                } else if s.is_forced {
                    format!("{} [Signs & Songs]", s.locale)
                } else {
                    s.locale.clone()
                })
                .collect::<Vec<_>>()
                .join(", "),
            output.display()
        ));
        mux::mux_episode_with_extras(
            &mux_req,
            &MuxExtras {
                chapters,
                cover: cover.clone(),
                cover_land: cover_land.clone(),
            },
        )
        .await?;
        let sub_locales = |cc: bool| {
            let mut seen = Vec::new();
            for s in mux_req.subtitles.iter().filter(|s| s.is_cc == cc) {
                if !seen.iter().any(|l: &String| same_locale(l, &s.locale)) {
                    seen.push(s.locale.clone());
                }
            }
            seen
        };
        Ok(ArchiveEntry {
            ids: Vec::new(),
            path: output.to_path_buf(),
            audio: mux_req.audios.iter().map(|a| a.locale.clone()).collect(),
            subtitles: sub_locales(false),
            cc: sub_locales(true),
            missing_fonts,
            ..Default::default()
        })
    }

    /// Cuts subtitle lines at the end of the video (see [`crate::subtrim`]).
    async fn trim_subtitles(&self, label: &str, video: &Path, subs: &[SubtitleInput]) {
        if subs.is_empty() {
            return;
        }
        let Some(limit) = mux::media_duration_ms(&self.opts.ffmpeg, video).await else {
            self.verbose(format!(
                "{label}: video length unknown, subtitle ends not checked"
            ));
            return;
        };
        for sub in subs {
            let Ok(bytes) = tokio::fs::read(&sub.path).await else {
                continue;
            };
            let Some((new, lines)) = crate::subtrim::trim_subtitle(&bytes, &sub.format, limit)
            else {
                continue;
            };
            match tokio::fs::write(&sub.path, new).await {
                Ok(()) => self.log(format!(
                    "{label}: {lines} subtitle line(s) in {} ran past the end of the video and were cut",
                    sub.locale
                )),
                Err(e) => self.log(format!(
                    "Warning: {label}: could not correct subtitle {}: {e}",
                    sub.path.display()
                )),
            }
        }
    }

    async fn fetch_subtitles(
        &self,
        label: &str,
        work_dir: &Path,
        locales: &[String],
        tracks: &BTreeMap<String, SubtitleInfo>,
        forced_tracks: &BTreeMap<String, SubtitleInfo>,
        is_cc: bool,
    ) -> Result<Vec<SubtitleInput>> {
        let mut items: Vec<(usize, String, SubtitleInfo, bool)> = Vec::new();
        for (idx, locale) in locales.iter().enumerate() {
            if let Some(track) = tracks.get(locale) {
                items.push((idx, locale.clone(), track.clone(), false));
            }
            if !is_cc {
                if let Some(forced_track) = forced_tracks.get(locale) {
                    items.push((idx, locale.clone(), forced_track.clone(), true));
                }
            }
        }
        let downloads = items
            .into_iter()
            .map(|(idx, locale, track, is_forced)| async move {
                let (kind, prefix) = if is_cc {
                    ("CC", "cc")
                } else if is_forced {
                    ("Signs & Songs", "forced")
                } else {
                    ("Subtitles", "subtitle")
                };
                let format = normalize_sub_format(&track.format, &track.url);
                self.emit_stage(label, format!("Loading {kind} {locale}"));
                let bytes = self
                    .fetch_media_bytes_with_retry(&track.url, &format!("{kind} {locale}"))
                    .await?;
                let path = work_dir.join(format!(
                    "{prefix}_{idx}_{}.{format}",
                    sanitize_component(&locale)
                ));
                mux::write_subtitle_file(&path, &bytes).await?;
                Ok::<_, CrdlError>(SubtitleInput {
                    path,
                    locale,
                    format,
                    is_cc,
                    is_forced,
                    is_main: !is_cc && !is_forced && idx == 0,
                })
            });
        stream::iter(downloads)
            .buffered(PARALLEL_SUBTITLES)
            .try_collect()
            .await
    }

    async fn fetch_and_decrypt_track(
        &self,
        job: &TrackJob<'_>,
        work_dir: &Path,
        state: &StateStore,
        label: &str,
    ) -> Result<()> {
        let TrackJob {
            key: track_key,
            representation_id,
            source,
            path,
            keys,
            desc: track_desc,
            ..
        } = job;
        let fingerprint = source.stable_fingerprint(representation_id);
        let already_downloaded = track_state(state, track_key)
            .map(|t| {
                t.complete
                    && t.fingerprint == fingerprint
                    && t.bytes_written > 0
                    && std::fs::metadata(path)
                        .map(|m| m.is_file() && m.len() == t.bytes_written)
                        .unwrap_or(false)
            })
            .unwrap_or(false);
        if !already_downloaded {
            match source {
                TrackSource::Segmented { init, segments } => {
                    self.download_segmented_track(
                        track_key,
                        init,
                        segments,
                        &fingerprint,
                        path,
                        work_dir,
                        state,
                        label,
                        track_desc,
                    )
                    .await?;
                }
                TrackSource::SingleFile { url } => {
                    self.download_single_file_track(
                        track_key,
                        url,
                        &fingerprint,
                        path,
                        work_dir,
                        state,
                        label,
                        track_desc,
                    )
                    .await?;
                }
            }
        } else {
            self.verbose(format!(
                "{label}: {track_desc} already fully downloaded (resume)"
            ));
        }

        let mut ts = track_state(state, track_key).unwrap_or_default();
        if !ts.decrypted {
            self.emit_track_status(track_key, TrackStatus::Decrypting);
            self.emit_stage(label, format!("Decrypting {track_desc}"));
            decrypt_file_with_fallback(path, keys, &self.opts.ffmpeg).await?;
            ts.fingerprint = fingerprint;
            ts.decrypted = true;
            update_and_flush_track_state(work_dir, state, track_key, &ts).await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_segmented_track(
        &self,
        track_key: &str,
        init: &Segment,
        segments: &[Segment],
        fingerprint: &str,
        path: &Path,
        work_dir: &Path,
        state: &StateStore,
        label: &str,
        track_desc: &str,
    ) -> Result<()> {
        let mut ts = track_state(state, track_key).unwrap_or_default();
        let existing_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let resumable = ts.fingerprint == fingerprint
            && ts.init_done
            && ts.bytes_written > 0
            && existing_len >= ts.bytes_written
            && ts.segments_done <= segments.len();
        if !resumable {
            let _ = std::fs::remove_file(path);
            ts = TrackState {
                fingerprint: fingerprint.to_string(),
                ..Default::default()
            };
            update_and_flush_track_state(work_dir, state, track_key, &ts).await?;

            let init_bytes = self.fetch_segment_with_retry(init, label).await?;
            let mut file = tokio::fs::File::create(path).await.map_err(|e| {
                CrdlError::Download(format!("Could not create {}: {e}", path.display()))
            })?;
            file.write_all(&init_bytes).await?;
            file.flush().await?;
            ts.init_done = true;
            ts.bytes_written = init_bytes.len() as u64;
            ts.segments_done = 0;
            ts.complete = false;
            update_and_flush_track_state(work_dir, state, track_key, &ts).await?;
        } else if existing_len > ts.bytes_written {
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .await
                .map_err(|e| {
                    CrdlError::Download(format!("Could not open {}: {e}", path.display()))
                })?;
            file.set_len(ts.bytes_written).await?;
        }

        if ts.complete {
            return Ok(());
        }

        let total = segments.len() as u64;
        let progress = self.start_progress(label, track_desc, total, ts.segments_done as u64);
        let workers = self.opts.workers.clamp(1, 12);
        let remaining: Vec<Segment> = segments.iter().skip(ts.segments_done).cloned().collect();
        let started = Instant::now();
        let mut session_bytes: u64 = 0;
        if !remaining.is_empty() {
            let fetch_stream = stream::iter(remaining.into_iter().map(|seg| {
                let label = label.to_string();
                async move { self.fetch_segment_with_retry(&seg, &label).await }
            }))
            .buffered(workers);
            futures::pin_mut!(fetch_stream);
            let mut file = tokio::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .await
                .map_err(|e| {
                    CrdlError::Download(format!("Could not open {}: {e}", path.display()))
                })?;
            let mut segments_since_flush: usize = 0;
            let mut last_flush = Instant::now();
            while let Some(result) = fetch_stream.next().await {
                let bytes = match result {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        if segments_since_flush > 0 {
                            let _ = file.flush().await;
                            let _ = flush_state(work_dir, state).await;
                        }
                        return Err(err);
                    }
                };
                if let Err(err) = file.write_all(&bytes).await {
                    if segments_since_flush > 0 {
                        let _ = flush_state(work_dir, state).await;
                    }
                    return Err(err.into());
                }
                ts.segments_done += 1;
                ts.bytes_written += bytes.len() as u64;
                session_bytes += bytes.len() as u64;
                set_track_state_in_memory(state, track_key, &ts);
                segments_since_flush += 1;
                if segments_since_flush >= 8 || last_flush.elapsed() >= Duration::from_secs(2) {
                    flush_state(work_dir, state).await?;
                    segments_since_flush = 0;
                    last_flush = Instant::now();
                }
                let bytes_per_sec =
                    session_bytes as f64 / started.elapsed().as_secs_f64().max(0.05);
                if let Some(p) = &progress {
                    p.inc(1);
                    p.set_message(format!(
                        "{track_desc} ({} · {})",
                        format_bytes(ts.bytes_written),
                        format_bytes_speed(bytes_per_sec),
                    ));
                }
                self.emit(DownloadEvent::Progress {
                    label: label.to_string(),
                    key: track_key.to_string(),
                    done: ts.segments_done as u64,
                    total,
                    bytes_done: ts.bytes_written,
                    bytes_per_sec,
                });
            }
        }
        ts.complete = true;
        update_and_flush_track_state(work_dir, state, track_key, &ts).await?;
        if let Some(p) = progress {
            p.finish_and_clear();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_single_file_track(
        &self,
        track_key: &str,
        url: &str,
        fingerprint: &str,
        path: &Path,
        work_dir: &Path,
        state: &StateStore,
        label: &str,
        track_desc: &str,
    ) -> Result<()> {
        let mut ts = track_state(state, track_key).unwrap_or_default();
        if ts.fingerprint == fingerprint
            && ts.complete
            && ts.bytes_written > 0
            && std::fs::metadata(path)
                .map(|m| m.is_file() && m.len() == ts.bytes_written)
                .unwrap_or(false)
        {
            return Ok(());
        }
        let _ = std::fs::remove_file(path);
        ts = TrackState {
            fingerprint: fingerprint.to_string(),
            ..Default::default()
        };
        update_and_flush_track_state(work_dir, state, track_key, &ts).await?;

        let max_attempts = self.opts.max_retries.max(2) + 1;
        let mut saw_rate_limit = false;
        let mut retry_after: Option<Duration> = None;
        let mut last_error = String::new();
        for attempt in 0..max_attempts {
            if attempt > 0 {
                let wait = self
                    .opts
                    .segment_retry_base
                    .saturating_mul(1u32 << (attempt - 1).min(10));
                tokio::time::sleep(wait).await;
            }
            let _ = tokio::fs::remove_file(path).await;
            let response = match self.client.media_request(url, None).send().await {
                Ok(resp) => resp,
                Err(e) => {
                    last_error = format!("Network error: {e}");
                    continue;
                }
            };
            let status = response.status();
            if !status.is_success() {
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    saw_rate_limit = true;
                    // The server named a wait time: stop hammering it and let
                    // the episode-level cooldown wait at least that long.
                    retry_after = retry_after_from_headers(response.headers());
                    if retry_after.is_some() {
                        last_error = format!("HTTP {}", status.as_u16());
                        break;
                    }
                }
                last_error = format!("HTTP {}", status.as_u16());
                continue;
            }
            let total = response.content_length().unwrap_or(0);
            let mut file = tokio::fs::File::create(path).await.map_err(|e| {
                CrdlError::Download(format!("Could not create {}: {e}", path.display()))
            })?;
            let progress = self.start_progress(label, track_desc, total, 0);
            let started = Instant::now();
            let mut body = response.bytes_stream();
            let mut written: u64 = 0;
            let mut stream_error: Option<String> = None;
            while let Some(chunk) = body.next().await {
                match chunk {
                    Ok(bytes) => {
                        file.write_all(&bytes).await?;
                        written += bytes.len() as u64;
                        let bytes_per_sec =
                            written as f64 / started.elapsed().as_secs_f64().max(0.05);
                        if let Some(p) = &progress {
                            p.inc(bytes.len() as u64);
                            p.set_message(format!(
                                "{track_desc} ({} · {})",
                                format_bytes(written),
                                format_bytes_speed(bytes_per_sec),
                            ));
                        }
                        self.emit(DownloadEvent::Progress {
                            label: label.to_string(),
                            key: track_key.to_string(),
                            done: written,
                            total,
                            bytes_done: written,
                            bytes_per_sec,
                        });
                    }
                    Err(e) => {
                        stream_error = Some(format!("Stream error: {e}"));
                        break;
                    }
                }
            }
            if let Some(p) = progress {
                p.finish_and_clear();
            }
            if let Some(err) = stream_error {
                last_error = err;
                let _ = tokio::fs::remove_file(path).await;
                continue;
            }
            file.flush().await?;
            drop(file);
            if total > 0 && written != total {
                last_error = format!("incomplete response: received {written} of {total} bytes");
                let _ = tokio::fs::remove_file(path).await;
                continue;
            }
            if written == 0 {
                last_error = "empty media response".into();
                let _ = tokio::fs::remove_file(path).await;
                continue;
            }
            ts.bytes_written = written;
            ts.complete = true;
            update_and_flush_track_state(work_dir, state, track_key, &ts).await?;
            return Ok(());
        }
        let _ = tokio::fs::remove_file(path).await;
        if saw_rate_limit {
            Err(CrdlError::RateLimited(
                format!("HTTP 429 while loading {track_desc}: {last_error}"),
                retry_after,
            ))
        } else {
            Err(CrdlError::Download(format!(
                "Could not load {track_desc} after {max_attempts} attempts: {last_error}"
            )))
        }
    }

    fn start_progress(
        &self,
        _label: &str,
        track_desc: &str,
        total: u64,
        initial: u64,
    ) -> Option<ProgressBar> {
        if !self.console_enabled() {
            return None;
        }
        let bar = if total > 0 {
            ProgressBar::new(total)
        } else {
            ProgressBar::new_spinner()
        };
        let template = if total > 0 {
            "{msg} [{bar:35}] {pos}/{len} ({eta})"
        } else {
            "{msg} [{spinner}] {pos} bytes"
        };
        if let Ok(style) = ProgressStyle::with_template(template) {
            bar.set_style(style.progress_chars("=> "));
        }
        let bar = self.bars.add(bar);
        bar.set_message(track_desc.to_string());
        if initial > 0 {
            bar.set_position(initial);
        }
        Some(bar)
    }

    async fn fetch_segment_with_retry(&self, segment: &Segment, label: &str) -> Result<Vec<u8>> {
        let max_attempts = self.opts.max_retries.max(2) + 1;
        let mut saw_rate_limit = false;
        let mut retry_after: Option<Duration> = None;
        let mut last_error = String::new();
        let range = segment
            .range
            .map(|(start, end)| format!("bytes={start}-{end}"));
        for attempt in 0..max_attempts {
            if attempt > 0 {
                let wait = self
                    .opts
                    .segment_retry_base
                    .saturating_mul(1u32 << (attempt - 1).min(10));
                tokio::time::sleep(wait).await;
            }
            let response = match self
                .client
                .media_request(&segment.url, range.as_deref())
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(e) => {
                    last_error = format!("Network error: {e}");
                    continue;
                }
            };
            let status = response.status();
            if !status.is_success() {
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    saw_rate_limit = true;
                    // The server named a wait time: stop hammering it and let
                    // the episode-level cooldown wait at least that long.
                    retry_after = retry_after_from_headers(response.headers());
                    if retry_after.is_some() {
                        last_error = format!("HTTP {}", status.as_u16());
                        break;
                    }
                }
                last_error = format!("HTTP {}", status.as_u16());
                continue;
            }
            match response.bytes().await {
                Ok(bytes) => {
                    if let Some((start, end)) = segment.range {
                        let expected = end.saturating_sub(start).saturating_add(1);
                        if bytes.len() as u64 != expected {
                            last_error = format!(
                                "Byte range {start}-{end} expected {expected} bytes, received {}",
                                bytes.len()
                            );
                            continue;
                        }
                    } else if bytes.is_empty() {
                        last_error = "empty segment response".into();
                        continue;
                    }
                    return Ok(bytes.to_vec());
                }
                Err(e) => {
                    last_error = format!("Could not read response: {e}");
                    continue;
                }
            }
        }
        if saw_rate_limit {
            Err(CrdlError::RateLimited(
                format!(
                    "HTTP 429 for segment {} ({label}): {last_error}",
                    segment.url
                ),
                retry_after,
            ))
        } else {
            Err(CrdlError::Download(format!(
                "Could not load segment {} after {max_attempts} attempts: {last_error}",
                segment.url
            )))
        }
    }

    /// The series poster URL, asked once per series and run (one small CMS request).
    async fn series_poster_url(&self, series_id: &str, label: &str) -> Option<String> {
        if series_id.trim().is_empty() {
            return None;
        }
        let mut cache = self.series_posters.lock().await;
        if let Some(url) = cache.get(series_id) {
            return url.clone();
        }
        let url = match self
            .client
            .series_poster_url(series_id, &self.locale_param())
            .await
        {
            Ok(url) => url,
            Err(e) => {
                self.verbose(format!("{label}: series poster unavailable: {e}"));
                None
            }
        };
        cache.insert(series_id.to_string(), url.clone());
        url
    }

    /// Downloads an image into `work_dir/<name>.<ext>`; a failure only costs the image.
    async fn fetch_image(
        &self,
        url: &str,
        work_dir: &Path,
        name: &str,
        what: &str,
    ) -> Option<PathBuf> {
        let path = work_dir.join(format!("{name}.{}", infer_image_ext(url)));
        match self.fetch_media_bytes_with_retry(url, what).await {
            Ok(bytes) if !bytes.is_empty() => match tokio::fs::write(&path, &bytes).await {
                Ok(()) => Some(path),
                Err(e) => {
                    self.log(format!(
                        "Warning: could not write {what} {}: {e}",
                        path.display()
                    ));
                    None
                }
            },
            Ok(_) => {
                self.log(format!(
                    "Warning: {what} response was empty; continuing without it."
                ));
                None
            }
            Err(e) => {
                self.log(format!(
                    "Warning: could not download {what} ({e}); continuing without it."
                ));
                None
            }
        }
    }

    async fn fetch_media_bytes_with_retry(&self, url: &str, what: &str) -> Result<Vec<u8>> {
        let max_attempts = self.opts.max_retries.max(2) + 1;
        let mut saw_rate_limit = false;
        let mut retry_after: Option<Duration> = None;
        let mut last_error = String::new();
        let absolute = if url.starts_with("http://") || url.starts_with("https://") {
            url.to_string()
        } else {
            Url::parse(self.client.base_url())
                .ok()
                .and_then(|b| b.join(url).ok())
                .map(|u| u.to_string())
                .unwrap_or_else(|| url.to_string())
        };
        for attempt in 0..max_attempts {
            if attempt > 0 {
                let wait = self
                    .opts
                    .segment_retry_base
                    .saturating_mul(1u32 << (attempt - 1).min(10));
                tokio::time::sleep(wait).await;
            }
            let response = match self.client.media_request(&absolute, None).send().await {
                Ok(resp) => resp,
                Err(e) => {
                    last_error = format!("Network error: {e}");
                    continue;
                }
            };
            let status = response.status();
            if !status.is_success() {
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    saw_rate_limit = true;
                    // The server named a wait time: stop hammering it and let
                    // the episode-level cooldown wait at least that long.
                    retry_after = retry_after_from_headers(response.headers());
                    if retry_after.is_some() {
                        last_error = format!("HTTP {}", status.as_u16());
                        break;
                    }
                }
                last_error = format!("HTTP {}", status.as_u16());
                continue;
            }
            match response.bytes().await {
                Ok(bytes) => return Ok(bytes.to_vec()),
                Err(e) => {
                    last_error = format!("Could not read response: {e}");
                    continue;
                }
            }
        }
        if saw_rate_limit {
            Err(CrdlError::RateLimited(
                format!("HTTP 429 for {what}: {last_error}"),
                retry_after,
            ))
        } else {
            Err(CrdlError::Download(format!(
                "Could not load {what} after {max_attempts} attempts: {last_error}"
            )))
        }
    }
}

fn episode_label(info: &EpisodeInfo) -> String {
    format!(
        "S{}E{} {}",
        info.season_number,
        info.episode_number,
        if info.title.trim().is_empty() {
            info.id.as_str()
        } else {
            info.title.trim()
        }
    )
}

/// Appends ` [id]` to the file name.
fn with_id_suffix(path: &Path, id: &str) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut name = format!("{stem} [{}]", sanitize_component(id));
    if let Some(ext) = path.extension() {
        name.push('.');
        name.push_str(&ext.to_string_lossy());
    }
    path.with_file_name(name)
}

fn infer_image_ext(url: &str) -> &'static str {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    match Path::new(clean)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "png",
        Some("webp") => "webp",
        Some("jpg" | "jpeg") => "jpg",
        _ => "jpg",
    }
}

/// Picks the requested seasons by the number shown on the website and sorts
/// them in series order.
fn select_seasons(
    mut seasons: Vec<Season>,
    selection: &Selection,
    series_id: &str,
) -> Result<Vec<Season>> {
    seasons.sort_by_key(Season::number);
    if selection.all_seasons {
        return Ok(seasons);
    }
    let wanted = selection
        .season
        .clone()
        .unwrap_or_else(|| SeasonSpec::single(1));
    // A number shown on the website wins over an internal one.
    let display_numbers: HashSet<i32> = seasons.iter().filter_map(Season::display_number).collect();
    let available: Vec<String> = seasons
        .iter()
        .map(|s| format!("{} ({})", s.number(), s.title))
        .collect();
    seasons.retain(|s| match s.display_number() {
        Some(d) => wanted.matches(d),
        None => {
            let n = s.number();
            wanted.matches(n) && !display_numbers.contains(&n)
        }
    });
    if seasons.is_empty() {
        return Err(CrdlError::InvalidInput(format!(
            "Season {wanted} was not found for series {series_id} (available: {}). Use --season N or --all-seasons.",
            available.join(", ")
        )));
    }
    Ok(seasons)
}

fn merge_episode_info(primary: EpisodeInfo, fallback: EpisodeInfo) -> EpisodeInfo {
    EpisodeInfo {
        id: if primary.id.trim().is_empty() {
            fallback.id
        } else {
            primary.id
        },
        title: if primary.title.trim().is_empty() {
            fallback.title
        } else {
            primary.title
        },
        description: if primary.description.trim().is_empty() {
            fallback.description
        } else {
            primary.description
        },
        audio_locale: if primary.audio_locale.trim().is_empty() {
            fallback.audio_locale
        } else {
            primary.audio_locale
        },
        episode_number: if primary.episode_number.is_zero() {
            fallback.episode_number
        } else {
            primary.episode_number
        },
        sequence_number: primary.sequence_number.or(fallback.sequence_number),
        season_number: if primary.season_number == 0 {
            fallback.season_number
        } else {
            primary.season_number
        },
        series_title: if primary.series_title.trim().is_empty() {
            fallback.series_title
        } else {
            primary.series_title
        },
        series_id: if primary.series_id.trim().is_empty() {
            fallback.series_id
        } else {
            primary.series_id
        },
        season_title: if primary.season_title.trim().is_empty() {
            fallback.season_title
        } else {
            primary.season_title
        },
        season_id: if primary.season_id.trim().is_empty() {
            fallback.season_id
        } else {
            primary.season_id
        },
        versions: if primary.versions.is_empty() {
            fallback.versions
        } else {
            primary.versions
        },
        subtitle_locales: if primary.subtitle_locales.is_empty() {
            fallback.subtitle_locales
        } else {
            primary.subtitle_locales
        },
        closed_captions_available: primary.closed_captions_available
            || fallback.closed_captions_available,
        availability_starts: if primary.availability_starts.trim().is_empty() {
            fallback.availability_starts
        } else {
            primary.availability_starts
        },
        thumbnail_url: if primary.thumbnail_url.trim().is_empty() {
            fallback.thumbnail_url
        } else {
            primary.thumbnail_url
        },
        air_date: if primary.air_date.trim().is_empty() {
            fallback.air_date
        } else {
            primary.air_date
        },
    }
}

fn load_state(work_dir: &Path, episode_id: &str) -> std::result::Result<ResumeState, String> {
    let path = work_dir.join("state.json");
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut state: ResumeState =
                serde_json::from_slice(&bytes).map_err(|e| format!("state.json invalid: {e}"))?;
            if state.episode_id != episode_id {
                state = ResumeState::for_episode(episode_id);
            }
            Ok(state)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(ResumeState::for_episode(episode_id))
        }
        Err(e) => Err(format!("state.json not readable: {e}")),
    }
}

struct StateStore {
    state: StdMutex<ResumeState>,
    flush_lock: Mutex<()>,
}

impl StateStore {
    fn new(state: ResumeState) -> Self {
        Self {
            state: StdMutex::new(state),
            flush_lock: Mutex::new(()),
        }
    }
}

fn track_state(store: &StateStore, key: &str) -> Option<TrackState> {
    lock_state(&store.state).tracks.get(key).cloned()
}

fn set_track_state_in_memory(store: &StateStore, key: &str, track: &TrackState) {
    let mut guard = lock_state(&store.state);
    guard.tracks.insert(key.to_string(), track.clone());
}

async fn flush_state(work_dir: &Path, store: &StateStore) -> Result<()> {
    // Serialize disk writes across parallel tracks so an older snapshot can
    // never overwrite a newer one after `spawn_blocking`.
    let _flush_guard = store.flush_lock.lock().await;
    let snapshot = lock_state(&store.state).clone();
    let dir = work_dir.to_path_buf();
    tokio::task::spawn_blocking(move || save_state(&dir, &snapshot))
        .await
        .map_err(|e| CrdlError::Download(format!("Failed to persist resume state: {e}")))?
}

async fn update_and_flush_track_state(
    work_dir: &Path,
    store: &StateStore,
    key: &str,
    track: &TrackState,
) -> Result<()> {
    set_track_state_in_memory(store, key, track);
    flush_state(work_dir, store).await
}

fn lock_state(state: &StdMutex<ResumeState>) -> std::sync::MutexGuard<'_, ResumeState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn save_state(work_dir: &Path, state: &ResumeState) -> Result<()> {
    let path = work_dir.join("state.json");
    let tmp = work_dir.join(format!(
        "state.json.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| CrdlError::Download(format!("Could not serialize resume state: {e}")))?;
    std::fs::write(&tmp, bytes).map_err(|e| {
        CrdlError::Download(format!(
            "Could not write resume state {}: {e}",
            tmp.display()
        ))
    })?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        CrdlError::Download(format!(
            "Could not save resume state {}: {e}",
            path.display()
        ))
    })?;
    Ok(())
}

/// Metadata-only listing without a playback/license request.
pub async fn list_tracks(config: &Config, url: &str, selection: &Selection) -> Result<()> {
    selection.validate()?;
    let client = CrunchyrollClient::from_config(config)?;
    let max_retries = config.max_retries;
    let cooldown = config.cooldown()?;
    let preferred = config.request_audio_locale();
    let locale = config.request_locale();

    async fn retry<T, F, Fut>(max_retries: u32, cooldown: Duration, mut op: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>> + Send,
    {
        let mut attempt = 0u32;
        loop {
            match op().await {
                Ok(v) => return Ok(v),
                Err(e) if e.is_rate_limit() && attempt < max_retries => {
                    let wait = cooldown.saturating_mul(1u32 << attempt.min(16));
                    eprintln!(
                        "Rate limit during metadata query ({e}); waiting {} and retrying.",
                        format_duration(wait)
                    );
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    let mut episodes: Vec<EpisodeInfo> = Vec::new();
    match parse_content_url(url)? {
        ContentRef::Episode(id) => {
            let pref = preferred.clone();
            let loc = locale.clone();
            let mut info = retry(max_retries, cooldown, || {
                let client = &client;
                let id = id.clone();
                let pref = pref.clone();
                let loc = loc.clone();
                async move { client.episode_info(&id, &pref, &loc).await }
            })
            .await?;
            if info.id.trim().is_empty() {
                info.id = id;
            }
            episodes.push(info);
        }
        ContentRef::Series(series_id) => {
            let pref = preferred.clone();
            let loc = locale.clone();
            let seasons_all = retry(max_retries, cooldown, || {
                let client = &client;
                let series_id = series_id.clone();
                let pref = pref.clone();
                let loc = loc.clone();
                async move { client.seasons(&series_id, &pref, &loc).await }
            })
            .await?;
            if seasons_all.is_empty() {
                return Err(CrdlError::Download(format!(
                    "No seasons found for series {series_id}"
                )));
            }
            let seasons = select_seasons(seasons_all, selection, &series_id)?;
            for season in seasons {
                let pref = preferred.clone();
                let loc = locale.clone();
                let season_id = season.id.clone();
                let mut eps = retry(max_retries, cooldown, || {
                    let client = &client;
                    let season_id = season_id.clone();
                    let pref = pref.clone();
                    let loc = loc.clone();
                    async move { client.season_episodes(&season_id, &pref, &loc).await }
                })
                .await?;
                for ep in &mut eps {
                    ep.fill_from_season(&season, &series_id);
                }
                if let Some(ep_spec) = &selection.episode {
                    eps.retain(|e| ep_spec.matches(e.episode_number));
                }
                eps.sort_by_key(|e| e.episode_number);
                episodes.extend(eps);
            }
        }
    }

    if episodes.is_empty() {
        return Err(CrdlError::Download("No matching episodes found".into()));
    }
    println!("Metadata query (no playback/license request; no active playback session).");
    for ep in episodes {
        let audio = ep.available_audio_locales(Some(&ep.id));
        let audio_versions = ep.audio_versions(Some(&ep.id));
        let subs = ep.available_subtitle_locales();
        let cc = ep.cc_candidates(Some(&ep.id));
        let label = format!(
            "S{}E{} - {}",
            ep.season_number,
            ep.episode_number,
            if ep.title.trim().is_empty() {
                ep.id.as_str()
            } else {
                ep.title.trim()
            }
        );
        println!("{label}  [{}]", ep.id);
        if !ep.series_title.trim().is_empty() {
            println!("  Series: {}", ep.series_title.trim());
        }
        if !ep.season_title.trim().is_empty() {
            println!("  Season: {}", ep.season_title.trim());
        }
        println!(
            "  Audio: {}",
            if audio.is_empty() {
                "-".to_string()
            } else {
                audio.join(", ")
            }
        );
        if audio_versions.len() > 1 {
            let detail: Vec<String> = audio_versions
                .iter()
                .map(|(locale, guid)| format!("{locale}={guid}"))
                .collect();
            println!("  Audio versions: {}", detail.join(", "));
        }
        println!(
            "  Subtitles: {}",
            if subs.is_empty() {
                "-".to_string()
            } else {
                subs.join(", ")
            }
        );
        if ep.closed_captions_available {
            println!(
                "  CC: available according to closed_captions_available (the metadata API does not expose exact CC locales per language; candidates: {})",
                if cc.is_empty() {
                    "-".to_string()
                } else {
                    cc.join(", ")
                }
            );
        } else {
            println!("  CC: not available according to closed_captions_available");
        }
    }
    Ok(())
}

/// Formats the configuration for `crdl config show` (without cookie/key contents).
pub fn describe_options(opts: &DownloadOptions) -> Vec<(String, String)> {
    vec![
        ("audio_lang".into(), opts.audio_langs.join(",")),
        ("subs_lang".into(), opts.subs_langs.join(",")),
        ("cc_lang".into(), opts.cc_langs.join(",")),
        (
            "main_audio_lang".into(),
            opts.main_audio_lang.clone().unwrap_or_default(),
        ),
        (
            "main_subs_lang".into(),
            opts.main_subs_lang.clone().unwrap_or_default(),
        ),
        (
            "track_name_lang".into(),
            opts.track_name_lang.as_str().into(),
        ),
        ("metadata_lang".into(), opts.metadata_lang.clone()),
        ("video_quality".into(), opts.video_quality.clone()),
        ("video_codec".into(), opts.video_codec.as_str().into()),
        ("audio_quality".into(), opts.audio_quality.clone()),
        ("output_template".into(), opts.output_template.clone()),
        ("output_dir".into(), opts.output_dir.display().to_string()),
        ("different_cuts".into(), opts.different_cuts.as_str().into()),
        (
            "download_delay".into(),
            format_duration(opts.download_delay),
        ),
        ("cooldown".into(), format_duration(opts.cooldown)),
        ("max_retries".into(), opts.max_retries.to_string()),
        ("workers".into(), opts.workers.to_string()),
        ("parallel_tracks".into(), opts.parallel_tracks.to_string()),
        ("resume".into(), opts.resume.to_string()),
        ("embed_chapters".into(), opts.embed_chapters.to_string()),
        ("embed_cover".into(), opts.embed_cover.to_string()),
        ("auto_fonts".into(), opts.auto_fonts.to_string()),
    ]
}

// Helper for tests/CLI so that `canonical_locale` does not go unused.
#[allow(dead_code)]
pub fn match_locale(available: &[String], wanted: &str) -> Option<String> {
    canonical_locale(available, wanted)
}

/// Most time one episode may spend in waits the server asked for (`Retry-After`).
const MAX_SERVER_DIRECTED_WAIT: Duration = Duration::from_secs(48 * 60 * 60);

/// Retry bookkeeping for rate/stream limits. Waits the server asked for do not
/// use up `max_retries`: the server said when to come back, so trying then is
/// no failed attempt (a multi-hour limit used to burn all attempts on 1 h
/// waits). They only end once [`MAX_SERVER_DIRECTED_WAIT`] is spent.
#[derive(Debug, Default)]
struct RateLimitRetry {
    /// Waits without a server-requested time; drives the doubling backoff.
    attempt: u32,
    /// All waits so far.
    tries: u32,
    server_waited: Duration,
}

impl RateLimitRetry {
    /// The wait before the next try, or `None` once retrying is pointless.
    fn next_wait(&mut self, base: Duration, max_retries: u32, err: &CrdlError) -> Option<Duration> {
        let wait = cooldown_wait(base, self.attempt, err);
        if err.retry_after().is_some() {
            if self.server_waited + wait > MAX_SERVER_DIRECTED_WAIT {
                return None;
            }
            self.server_waited += wait;
        } else {
            if self.attempt >= max_retries {
                return None;
            }
            self.attempt += 1;
        }
        self.tries += 1;
        Some(wait)
    }
}

/// Wait time before retrying after a rate/stream limit: the configured
/// cooldown doubled per attempt, but never shorter than a `Retry-After` the
/// server sent.
fn cooldown_wait(base: Duration, attempt: u32, err: &CrdlError) -> Duration {
    let backoff = base.saturating_mul(1u32 << attempt.min(16));
    err.retry_after()
        .map_or(backoff, |requested| backoff.max(requested))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cooldown_wait_respects_retry_after_but_never_shortens_backoff() {
        let base = Duration::from_secs(60);
        let plain = CrdlError::rate_limited("HTTP 429");
        assert_eq!(cooldown_wait(base, 0, &plain), Duration::from_secs(60));
        assert_eq!(cooldown_wait(base, 2, &plain), Duration::from_secs(240));

        let longer = CrdlError::RateLimited("HTTP 429".into(), Some(Duration::from_secs(300)));
        assert_eq!(cooldown_wait(base, 0, &longer), Duration::from_secs(300));
        assert_eq!(cooldown_wait(base, 3, &longer), Duration::from_secs(480));

        let shorter = CrdlError::RateLimited("HTTP 429".into(), Some(Duration::from_secs(5)));
        assert_eq!(cooldown_wait(base, 0, &shorter), Duration::from_secs(60));

        let stream = CrdlError::StreamLimit("TOO_MANY_ACTIVE_STREAMS".into());
        assert_eq!(cooldown_wait(base, 1, &stream), Duration::from_secs(120));
    }

    #[test]
    fn server_directed_waits_do_not_use_up_retries() {
        let base = Duration::from_secs(60);
        let hour = Duration::from_secs(3600);
        let server = CrdlError::RateLimited("4294".into(), Some(hour));
        let mut retry = RateLimitRetry::default();
        // Far more than max_retries (5) server-directed hourly waits are allowed …
        for _ in 0..20 {
            assert_eq!(retry.next_wait(base, 5, &server), Some(hour));
        }
        assert_eq!(retry.attempt, 0);
        // … until the 48 h budget is spent.
        for _ in 20..48 {
            assert!(retry.next_wait(base, 5, &server).is_some());
        }
        assert_eq!(retry.next_wait(base, 5, &server), None);

        // Without a server time, max_retries still ends it.
        let plain = CrdlError::rate_limited("HTTP 429");
        let mut retry = RateLimitRetry::default();
        for i in 0..5 {
            assert_eq!(retry.next_wait(base, 5, &plain), Some(base * (1 << i)));
        }
        assert_eq!(retry.next_wait(base, 5, &plain), None);
        assert_eq!(retry.tries, 5);
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn all_sorted_with_main_first_and_fallback_warning() {
        let available = strings(&["ja-JP", "de-DE", "en-US"]);
        let sel = resolve_track_selection(
            &available,
            &strings(&["ALL"]),
            Some("de-DE"),
            "Audio",
            "ja-JP",
            true,
        );
        assert_eq!(sel.selected[0], "de-DE");
        assert!(sel.selected.contains(&"ja-JP".into()));
        assert!(sel.selected.contains(&"en-US".into()));
        assert_eq!(sel.selected.len(), 3);
        assert!(sel.warnings.is_empty());

        // Main language missing -> warning + first track becomes default.
        let sel = resolve_track_selection(
            &available,
            &strings(&["ja-JP", "en-US"]),
            Some("fr-FR"),
            "Audio",
            "ja-JP",
            true,
        );
        assert_eq!(sel.selected, strings(&["ja-JP", "en-US"]));
        assert_eq!(sel.main_index, Some(0));
        assert!(sel.main_fallback);
        assert!(sel
            .warnings
            .iter()
            .any(|w| w.contains("fr-FR") && w.contains("Falling back")));
    }

    #[test]
    fn main_added_first_even_if_only_other_requested() {
        let available = strings(&["ja-JP", "de-DE", "en-US"]);
        let sel = resolve_track_selection(
            &available,
            &strings(&["ja-JP"]),
            Some("de-DE"),
            "Audio",
            "ja-JP",
            true,
        );
        assert_eq!(sel.selected, strings(&["de-DE", "ja-JP"]));
        assert_eq!(sel.main_index, Some(0));
        assert!(!sel.notes.is_empty());
    }

    #[test]
    fn requested_missing_warns_and_is_skipped() {
        let available = strings(&["ja-JP", "de-DE"]);
        let sel = resolve_track_selection(
            &available,
            &strings(&["fr-FR", "de-DE"]),
            None,
            "Subtitles",
            "en-US",
            false,
        );
        assert_eq!(sel.selected, strings(&["de-DE"]));
        assert!(sel.warnings.iter().any(|w| w.contains("fr-FR")));
    }

    #[test]
    fn missing_main_subs_falls_back_to_first_available() {
        let available = strings(&["en-US", "de-DE"]);
        let sel = resolve_track_selection(
            &available,
            &strings(&["de-DE"]),
            Some("fr-FR"),
            "Subtitles",
            "en-US",
            true,
        );
        assert_eq!(sel.selected, strings(&["de-DE"]));
        assert!(sel.main_fallback);
        assert!(sel.warnings.iter().any(|w| w.contains("fr-FR")));
    }

    #[test]
    fn main_missing_subs_with_empty_selection_uses_first_available() {
        let available = strings(&["en-US", "de-DE"]);
        let sel = resolve_track_selection(
            &available,
            &strings(&["fr-FR"]),
            Some("es-ES"),
            "Subtitles",
            "en-US",
            true,
        );
        assert_eq!(sel.selected, strings(&["en-US"]));
        assert!(sel.warnings.iter().any(|w| w.contains("es-ES")));
    }

    #[test]
    fn subtitle_without_request_or_main_selects_nothing() {
        let available = strings(&["de-DE"]);
        let sel = resolve_track_selection(&available, &[], None, "Subtitles", "en-US", false);
        assert!(sel.selected.is_empty());
        assert!(sel.warnings.is_empty());
    }

    #[test]
    fn cc_all_and_explicit() {
        let available = strings(&["de-DE", "en-US"]);
        let sel =
            resolve_track_selection(&available, &strings(&["ALL"]), None, "CC", "en-US", false);
        assert_eq!(sel.selected, strings(&["en-US", "de-DE"]));
        let sel =
            resolve_track_selection(&available, &strings(&["de-DE"]), None, "CC", "en-US", false);
        assert_eq!(sel.selected, strings(&["de-DE"]));
    }

    #[test]
    fn sub_format_normalization() {
        assert_eq!(normalize_sub_format("ASS", "x"), "ass");
        assert_eq!(normalize_sub_format("", "https://x/a.vtt?t=1"), "vtt");
        assert_eq!(normalize_sub_format("webvtt", "x"), "vtt");
        assert_eq!(normalize_sub_format("", "x.ass"), "ass");
    }

    #[test]
    fn state_roundtrip_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = ResumeState::for_episode("GE1");
        state.tracks.insert(
            "video".into(),
            TrackState {
                fingerprint: "fp".into(),
                init_done: true,
                segments_done: 3,
                bytes_written: 123,
                complete: false,
                decrypted: false,
            },
        );
        save_state(dir.path(), &state).unwrap();
        let loaded = load_state(dir.path(), "GE1").unwrap();
        assert_eq!(loaded.tracks["video"].segments_done, 3);
        // Different episode -> fresh state.
        let other = load_state(dir.path(), "GE2").unwrap();
        assert!(other.tracks.is_empty());
        std::fs::write(dir.path().join("state.json"), b"not json").unwrap();
        assert!(load_state(dir.path(), "GE1").is_err());
    }

    fn make_season(id: &str, season_number: i32, display: Option<&str>, title: &str) -> Season {
        let json = serde_json::json!({
            "id": id,
            "season_number": season_number,
            "season_display_number": display,
            "title": title,
        });
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn select_seasons_supports_ranges_and_display_number_precedence() {
        let seasons = vec![
            make_season("S1", 1, None, "Season 1"),
            make_season("S2_INTERNAL", 2, None, "Internal Season 2"),
            make_season("S2_DISPLAY", 5, Some("2"), "Gap Series Season 2"),
            make_season("S3", 6, Some("3"), "Season 3"),
        ];

        // Range 1,2 picks S1 (fallback) and S2_DISPLAY (display_number beats internal 2).
        let sel = Selection {
            season: Some("1,2".parse().unwrap()),
            all_seasons: false,
            episode: None,
        };
        let picked = select_seasons(seasons.clone(), &sel, "GSER").unwrap();
        let ids: Vec<&str> = picked.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["S1", "S2_DISPLAY"]);

        // Range 2-3 picks S2_DISPLAY and S3.
        let sel = Selection {
            season: Some("2-3".parse().unwrap()),
            all_seasons: false,
            episode: None,
        };
        let picked = select_seasons(seasons.clone(), &sel, "GSER").unwrap();
        let ids: Vec<&str> = picked.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["S2_DISPLAY", "S3"]);

        // Missing season preserves exact error format with available seasons.
        let sel = Selection {
            season: Some("4".parse().unwrap()),
            all_seasons: false,
            episode: None,
        };
        let err = select_seasons(seasons, &sel, "GSER")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Season 4 was not found"), "{err}");
        assert!(err.contains("2 (Gap Series Season 2)"), "{err}");
    }

    #[test]
    fn selection_validate_checks_ranges_and_conflicts() {
        let valid = Selection {
            season: Some("1,3-4".parse().unwrap()),
            all_seasons: false,
            episode: Some("1-3,7.5,10".parse().unwrap()),
        };
        assert!(valid.validate().is_ok());

        let conflict = Selection {
            season: Some(SeasonSpec::single(1)),
            all_seasons: true,
            episode: None,
        };
        assert!(conflict.validate().is_err());

        let invalid_season = Selection {
            season: Some(SeasonSpec::single(0)),
            all_seasons: false,
            episode: None,
        };
        assert!(invalid_season.validate().is_err());

        let invalid_episode = Selection {
            season: None,
            all_seasons: false,
            episode: Some(EpisodeSpec::single(EpisodeNumber::from(0))),
        };
        assert!(invalid_episode.validate().is_err());
    }

    #[test]
    fn collected_subtitles_preserves_both_full_and_dub_forced_signs_tracks() {
        let sub = |lang: &str, url: &str| SubtitleInfo {
            language: lang.into(),
            format: "ass".into(),
            url: url.into(),
        };
        let mut de_dub = PlaybackResponse::default();
        de_dub.subtitles.insert(
            "de-DE".into(),
            sub("de-DE", "https://cdn.test/subs/de-signs.ass?sig=1"),
        );
        de_dub.subtitles.insert(
            "en-US".into(),
            sub("en-US", "https://cdn.test/subs/en-full.ass?sig=1"),
        );

        let mut ja_orig = PlaybackResponse::default();
        ja_orig.subtitles.insert(
            "de-DE".into(),
            sub("de-DE", "https://cdn.test/subs/de-full.ass?sig=2"),
        );
        ja_orig.subtitles.insert(
            "en-US".into(),
            sub("en-US", "https://cdn.test/subs/en-full.ass?sig=2"),
        );

        let mut en_dub = PlaybackResponse::default();
        en_dub.subtitles.insert(
            "en-US".into(),
            sub("en-US", "https://cdn.test/subs/en-full.ass?sig=3"),
        );

        // Even when de-DE dub is opened FIRST, full de-DE from ja-JP is NOT lost,
        // and de-DE Signs & Songs is kept in `forced`! Identical en-US URLs are deduplicated.
        let mut collected = CollectedSubtitles::default();
        collected.merge(&de_dub, "de-DE");
        collected.merge(&ja_orig, "ja-JP");
        collected.merge(&en_dub, "en-US");
        let (regular, forced, _captions) = collected.resolve();

        assert_eq!(
            regular["de-DE"].url,
            "https://cdn.test/subs/de-full.ass?sig=2"
        );
        assert_eq!(
            forced["de-DE"].url,
            "https://cdn.test/subs/de-signs.ass?sig=1"
        );
        assert_eq!(
            regular["en-US"].url,
            "https://cdn.test/subs/en-full.ass?sig=1"
        );
        assert!(
            !forced.contains_key("en-US"),
            "identical path with different query token must not duplicate"
        );
    }
}

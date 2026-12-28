use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{broadcast, mpsc, watch, Mutex, Notify},
    task::JoinSet,
};

use crate::{
    api::{CrunchyrollClient, EpisodeInfo},
    config::{
        Config, DEFAULT_OUTPUT_TEMPLATE, MEDIA_SERVER_OUTPUT_TEMPLATE, SHORT_OUTPUT_TEMPLATE,
    },
    download::{DownloadEngine, DownloadEvent, DownloadOptions, PlannedTrack, TrackStatus},
    error::{CrdlError, Result},
    manifest::VideoCodec,
    mux,
    util::{
        clean_season_title, contains_all, expand_tilde, parse_languages, render_output_template,
        DifferentCuts, EpisodeNumber, FilenameChars, OutputMeta, TrackNameLang,
    },
    widevine::{self, Device},
};

pub const MAX_LOG_ENTRIES: usize = 1000;
const SSE_CHANNEL_CAPACITY: usize = 512;
const MAX_CONSECUTIVE_FAILURES: usize = 3;
pub const MAX_PARALLEL_EPISODES: usize = 4;
/// Segments of many tracks can finish within milliseconds of each other; the
/// browser animates between updates, so it does not need every single one.
const PROGRESS_BROADCAST_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthKey {
    api_base_url: String,
    etp_rt: String,
    device_id: String,
}

impl AuthKey {
    fn from_config(config: &Config) -> Self {
        Self {
            api_base_url: config.api_base_url.trim().to_string(),
            etp_rt: config.etp_rt.trim().to_string(),
            device_id: config.device_id.trim().to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeviceKey {
    wvd: String,
    client_id: String,
    private_key: String,
}

impl DeviceKey {
    fn from_config(config: &Config) -> Self {
        Self {
            wvd: config.wvd.trim().to_string(),
            client_id: config.client_id.trim().to_string(),
            private_key: config.private_key.trim().to_string(),
        }
    }
}

/// Caches the HTTP/2 Crunchyroll client (with its bearer token and device ID)
/// and the parsed Widevine device across requests and queued downloads.
#[derive(Default)]
pub struct RuntimeCache {
    client: Option<(AuthKey, CrunchyrollClient)>,
    device: Option<(DeviceKey, Device)>,
}

impl RuntimeCache {
    pub fn client(&mut self, config: &Config) -> Result<CrunchyrollClient> {
        let key = AuthKey::from_config(config);
        if let Some((cached_key, client)) = &self.client {
            if *cached_key == key {
                return Ok(client.clone());
            }
        }
        let client = CrunchyrollClient::from_config(config)?;
        self.client = Some((key, client.clone()));
        Ok(client)
    }

    pub fn device(&mut self, config: &Config) -> Result<Device> {
        let key = DeviceKey::from_config(config);
        if let Some((cached_key, device)) = &self.device {
            if *cached_key == key {
                return Ok(device.clone());
            }
        }
        let device = widevine::load_device(config)?;
        self.device = Some((key, device.clone()));
        Ok(device)
    }

    pub fn invalidate_client(&mut self) {
        self.client = None;
    }

    pub fn invalidate_device(&mut self) {
        self.device = None;
    }
}

/// Masked view of `Config` safe to serialize to the browser (never includes raw `etp_rt`).
#[derive(Debug, Clone, Serialize)]
pub struct ConfigView {
    pub etp_rt_set: bool,
    pub missing_setup: Vec<String>,
    pub device_id: String,
    pub api_base_url: String,
    pub wvd: String,
    pub client_id: String,
    pub private_key: String,
    pub audio_lang: String,
    pub subs_lang: String,
    pub cc_lang: String,
    pub main_language: String,
    pub main_audio_lang: String,
    pub main_subs_lang: String,
    pub track_name_lang: String,
    pub metadata_lang: String,
    pub request_locale: String,
    pub video_quality: String,
    pub video_codec: String,
    pub audio_quality: String,
    pub output_template: String,
    pub clean_season_titles: bool,
    pub filename_chars: String,
    pub different_cuts: String,
    pub output_dir: String,
    /// `output_dir` as an absolute path, for display.
    pub resolved_output_dir: String,
    /// Absolute path used when no output directory is set.
    pub default_output_dir: String,
    /// In Docker: the host folder that is mounted as `/downloads`.
    pub host_downloads: Option<String>,
    pub download_delay: String,
    pub cooldown: String,
    pub max_retries: u32,
    pub workers: usize,
    pub parallel_episodes: usize,
    pub parallel_tracks: usize,
    pub segment_retry_base_ms: u64,
    pub resume: bool,
    pub autosave: bool,
    pub embed_chapters: bool,
    pub embed_cover: bool,
    pub auto_fonts: bool,
    pub font_dirs: Vec<String>,
    pub attachments: Vec<String>,
    pub ffmpeg: String,
}

/// Path as shown in the Web UI: relative paths such as `.` become absolute.
pub fn display_dir(path: &Path) -> String {
    if path.is_absolute() {
        return path.display().to_string();
    }
    let joined = std::env::current_dir().unwrap_or_default().join(path);
    // Rebuilding from the components removes `.` parts.
    joined
        .components()
        .collect::<PathBuf>()
        .display()
        .to_string()
}

impl ConfigView {
    pub fn from_config(config: &Config) -> Self {
        let mut missing_setup = Vec::new();
        if config.etp_rt.trim().is_empty() {
            missing_setup.push("etp_rt cookie".to_string());
        }
        let has_device = config.wvd_path().is_some()
            || (config.client_id_path().is_some() && config.private_key_path().is_some());
        if !has_device {
            missing_setup.push("Widevine device (.wvd or client_id + private_key)".to_string());
        }
        if mux::resolve_ffmpeg(config).is_err() {
            missing_setup.push("FFmpeg".to_string());
        }

        Self {
            etp_rt_set: !config.etp_rt.trim().is_empty(),
            missing_setup,
            device_id: config.device_id.clone(),
            api_base_url: config.api_base_url.clone(),
            wvd: config.wvd.clone(),
            client_id: config.client_id.clone(),
            private_key: config.private_key.clone(),
            audio_lang: config.audio_lang.clone(),
            subs_lang: config.subs_lang.clone(),
            cc_lang: config.cc_lang.clone(),
            main_language: config.main_language.clone(),
            main_audio_lang: config.main_audio_lang.clone(),
            main_subs_lang: config.main_subs_lang.clone(),
            track_name_lang: config.track_name_lang.as_str().to_string(),
            metadata_lang: config.metadata_lang.clone(),
            request_locale: config.request_locale(),
            video_quality: config.video_quality.clone(),
            video_codec: config.video_codec.clone(),
            audio_quality: config.audio_quality.clone(),
            output_template: config.output_template.clone(),
            clean_season_titles: config.clean_season_titles,
            filename_chars: config.filename_chars.as_str().to_string(),
            different_cuts: config.different_cuts.as_str().to_string(),
            output_dir: config.output_dir.clone(),
            resolved_output_dir: display_dir(&config.output_dir_path()),
            default_output_dir: display_dir(Path::new(".")),
            host_downloads: std::env::var("CRDL_HOST_DOWNLOADS")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            download_delay: config.download_delay.clone(),
            cooldown: config.cooldown.clone(),
            max_retries: config.max_retries,
            workers: config.workers,
            parallel_episodes: config.parallel_episodes,
            parallel_tracks: config.parallel_tracks,
            segment_retry_base_ms: config.segment_retry_base_ms,
            resume: config.resume,
            autosave: config.autosave,
            embed_chapters: config.embed_chapters,
            embed_cover: config.embed_cover,
            auto_fonts: config.auto_fonts,
            font_dirs: config.font_dirs.clone(),
            attachments: config.attachments.clone(),
            ffmpeg: config.ffmpeg.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub ts: String,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Waiting,
    Running,
    Cancelling,
    Done,
    Skipped,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Waiting | Self::Running | Self::Cancelling)
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Skipped | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackProgressView {
    pub key: String,
    pub track: String,
    pub status: TrackStatus,
    pub done: u64,
    pub total: u64,
    pub bytes_done: u64,
    pub bytes_per_sec: f64,
    #[serde(skip)]
    pub bandwidth: u64,
}

impl TrackProgressView {
    fn fraction(&self) -> f64 {
        if self.status == TrackStatus::Done {
            1.0
        } else if self.total == 0 {
            0.0
        } else {
            (self.done as f64 / self.total as f64).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct EnqueueOptions {
    pub audio_langs: Option<Vec<String>>,
    pub subs_langs: Option<Vec<String>>,
    pub cc_langs: Option<Vec<String>>,
    pub main_audio_lang: Option<String>,
    pub main_subs_lang: Option<String>,
    pub track_name_lang: Option<String>,
    pub metadata_lang: Option<String>,
    pub video_quality: Option<String>,
    pub video_codec: Option<String>,
    pub audio_quality: Option<String>,
    pub output_template: Option<String>,
    pub output_dir: Option<String>,
    pub clean_season_titles: Option<bool>,
    pub filename_chars: Option<String>,
    pub embed_chapters: Option<bool>,
    pub embed_cover: Option<bool>,
    pub auto_fonts: Option<bool>,
    pub attachments: Option<Vec<String>>,
    pub overwrite: Option<bool>,
    pub no_resume: Option<bool>,
    pub debug_manifest: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ResolvedJobOptions {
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
    pub output_dir: PathBuf,
    pub clean_season_titles: bool,
    pub filename_chars: FilenameChars,
    pub embed_chapters: bool,
    pub embed_cover: bool,
    pub auto_fonts: bool,
    pub attachments: Vec<PathBuf>,
    pub overwrite: bool,
    pub no_resume: bool,
    pub debug_manifest: bool,
}

impl ResolvedJobOptions {
    pub fn from_enqueue(opts: &EnqueueOptions, config: &Config) -> Result<Self> {
        let audio_langs = match &opts.audio_langs {
            Some(list) => clean_lang_vec(list),
            None => parse_languages(&config.audio_lang),
        };
        let subs_langs = match &opts.subs_langs {
            Some(list) => clean_lang_vec(list),
            None => parse_languages(&config.subs_lang),
        };
        let cc_langs = match &opts.cc_langs {
            Some(list) => clean_lang_vec(list),
            None => parse_languages(&config.cc_lang),
        };

        let main_audio_lang = match &opts.main_audio_lang {
            Some(s) => non_empty_trimmed(s),
            None => config.effective_main_audio(),
        };
        let main_subs_lang = match &opts.main_subs_lang {
            Some(s) => non_empty_trimmed(s),
            None => config.effective_main_subs(),
        };

        let track_name_lang = match &opts.track_name_lang {
            Some(s) if !s.trim().is_empty() => parse_track_name_lang(s)?,
            _ => config.track_name_lang,
        };

        let metadata_lang = match &opts.metadata_lang {
            Some(s) if !s.trim().is_empty() => normalize_metadata_locale(s),
            _ => config.request_locale(),
        };

        let video_quality = opts
            .video_quality
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_else(|| config.video_quality.clone());

        let video_codec_raw = opts
            .video_codec
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_else(|| config.video_codec.clone());
        let video_codec = parse_video_codec(&video_codec_raw)?;

        let audio_quality = opts
            .audio_quality
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_else(|| config.audio_quality.clone());

        let raw_template = opts
            .output_template
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&config.output_template);
        let output_template = resolve_template_preset(raw_template).to_string();
        validate_output_template(&output_template)?;

        let output_dir = match opts
            .output_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(d) => expand_tilde(d),
            None => config.output_dir_path(),
        };

        let clean_season_titles = opts
            .clean_season_titles
            .unwrap_or(config.clean_season_titles);

        let filename_chars = match &opts.filename_chars {
            Some(s) if !s.trim().is_empty() => parse_filename_chars(s)?,
            _ => config.filename_chars,
        };

        let embed_chapters = opts.embed_chapters.unwrap_or(config.embed_chapters);
        let embed_cover = opts.embed_cover.unwrap_or(config.embed_cover);
        let auto_fonts = opts.auto_fonts.unwrap_or(config.auto_fonts);
        let attachments = match &opts.attachments {
            Some(list) => list
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(expand_tilde)
                .collect(),
            None => config.attachment_paths(),
        };

        Ok(Self {
            audio_langs,
            subs_langs,
            cc_langs,
            main_audio_lang,
            main_subs_lang,
            track_name_lang,
            metadata_lang,
            video_quality,
            video_codec,
            audio_quality,
            output_template,
            output_dir,
            clean_season_titles,
            filename_chars,
            embed_chapters,
            embed_cover,
            auto_fonts,
            attachments,
            overwrite: opts.overwrite.unwrap_or(false),
            no_resume: opts.no_resume.unwrap_or(false),
            debug_manifest: opts.debug_manifest.unwrap_or(false),
        })
    }

    pub fn to_download_options(
        &self,
        config: &Config,
        ffmpeg: PathBuf,
        cancel: watch::Receiver<bool>,
        event_tx: mpsc::UnboundedSender<DownloadEvent>,
    ) -> Result<DownloadOptions> {
        Ok(DownloadOptions {
            audio_langs: self.audio_langs.clone(),
            subs_langs: self.subs_langs.clone(),
            cc_langs: self.cc_langs.clone(),
            main_audio_lang: self.main_audio_lang.clone(),
            main_subs_lang: self.main_subs_lang.clone(),
            track_name_lang: self.track_name_lang,
            metadata_lang: self.metadata_lang.clone(),
            video_quality: self.video_quality.clone(),
            video_codec: self.video_codec,
            audio_quality: self.audio_quality.clone(),
            output_template: self.output_template.clone(),
            clean_season_titles: self.clean_season_titles,
            filename_chars: self.filename_chars,
            different_cuts: config.different_cuts,
            output_dir: self.output_dir.clone(),
            download_delay: config.download_delay()?,
            cooldown: config.cooldown()?,
            max_retries: config.max_retries,
            workers: config.workers,
            parallel_tracks: config.parallel_tracks,
            segment_retry_base: config.segment_retry_base(),
            resume: !self.no_resume && config.resume,
            overwrite: self.overwrite,
            embed_chapters: self.embed_chapters,
            embed_cover: self.embed_cover,
            auto_fonts: self.auto_fonts,
            font_dirs: config.font_dir_paths(),
            attachments: self.attachments.clone(),
            ffmpeg,
            quiet: true,
            verbose: false,
            debug_manifest: self.debug_manifest,
            interactive_ui: true,
            event_tx: Some(event_tx),
            cancel: Some(cancel),
        })
    }
}

#[derive(Debug, Clone)]
pub struct WebJob {
    pub id: u64,
    pub episode: EpisodeInfo,
    pub options: ResolvedJobOptions,
    pub status: JobStatus,
    pub stage: String,
    pub cooldown: u64,
    pub tracks: Vec<TrackProgressView>,
    pub output: Option<String>,
    pub error: Option<String>,
    pub missing_fonts: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebJobView {
    pub id: u64,
    pub episode_id: String,
    pub title: String,
    pub series_title: String,
    pub thumbnail_url: String,
    pub status: JobStatus,
    pub stage: String,
    pub cooldown: u64,
    pub overall_progress: Option<f64>,
    pub total_bytes_per_sec: f64,
    pub tracks: Vec<TrackProgressView>,
    pub output: Option<String>,
    pub error: Option<String>,
    pub missing_fonts: Vec<String>,
    pub video_quality: String,
    pub video_codec: String,
    pub audio_summary: String,
    pub subs_summary: String,
    pub cc_summary: String,
    pub embed_chapters: bool,
    pub embed_cover: bool,
    pub auto_fonts: bool,
    pub overwrite: bool,
    pub no_resume: bool,
}

impl WebJob {
    pub fn display_title(&self) -> String {
        let ep = &self.episode;
        let code = if ep.season_number > 0 || !ep.episode_number.is_zero() {
            format!("S{:02}E{:02}", ep.season_number.max(0), ep.episode_number)
        } else {
            String::new()
        };
        let series = ep.series_title.trim();
        let title = ep.title.trim();
        match (series.is_empty(), code.is_empty(), title.is_empty()) {
            (false, false, false) => format!("{series} - {code} - {title}"),
            (false, false, true) => format!("{series} - {code}"),
            (false, true, false) => format!("{series} - {title}"),
            (true, false, false) => format!("{code} - {title}"),
            (true, false, true) => code,
            (true, true, false) => title.to_string(),
            (false, true, true) => series.to_string(),
            (true, true, true) => ep.id.clone(),
        }
    }

    /// Adds newly announced tracks and refines known ones. Progress is kept
    /// when the same plan is announced again after a rate-limit retry.
    pub fn plan_tracks(&mut self, planned: Vec<PlannedTrack>) {
        self.tracks
            .retain(|t| planned.iter().any(|p| p.key == t.key));
        for plan in planned {
            match self.tracks.iter_mut().find(|t| t.key == plan.key) {
                Some(track) => {
                    // Without a manifest the plan only knows the language.
                    if plan.bandwidth > 0 {
                        track.track = plan.name;
                        track.bandwidth = plan.bandwidth;
                        track.done = plan.done;
                        track.total = plan.total;
                        track.bytes_done = plan.bytes_done;
                    }
                }
                None => self.tracks.push(TrackProgressView {
                    key: plan.key,
                    track: plan.name,
                    status: TrackStatus::Waiting,
                    done: plan.done,
                    total: plan.total,
                    bytes_done: plan.bytes_done,
                    bytes_per_sec: 0.0,
                    bandwidth: plan.bandwidth,
                }),
            }
        }
    }

    pub fn to_view(&self) -> WebJobView {
        // Weighted by bitrate: every track has about the same number of
        // segments, but the video ones are many times larger.
        let total_weight: f64 = self.tracks.iter().map(|t| t.bandwidth as f64).sum();
        let overall_progress = if self.status == JobStatus::Done {
            Some(1.0)
        } else if total_weight > 0.0 {
            let done: f64 = self
                .tracks
                .iter()
                .map(|t| t.bandwidth as f64 * t.fraction())
                .sum();
            Some((done / total_weight).clamp(0.0, 1.0))
        } else {
            None
        };

        let total_bytes_per_sec = if matches!(self.status, JobStatus::Running) {
            self.tracks
                .iter()
                .filter(|tr| tr.status == TrackStatus::Downloading)
                .map(|tr| tr.bytes_per_sec)
                .sum()
        } else {
            0.0
        };

        WebJobView {
            id: self.id,
            episode_id: self.episode.id.clone(),
            title: self.display_title(),
            series_title: self.episode.series_title.clone(),
            thumbnail_url: self.episode.thumbnail_url.clone(),
            status: self.status,
            stage: self.stage.clone(),
            cooldown: self.cooldown,
            overall_progress,
            total_bytes_per_sec,
            tracks: self.tracks.clone(),
            output: self.output.clone(),
            error: self.error.clone(),
            missing_fonts: self.missing_fonts.clone(),
            video_quality: self.options.video_quality.clone(),
            video_codec: self.options.video_codec.as_str().to_string(),
            audio_summary: summarize_langs(&self.options.audio_langs),
            subs_summary: summarize_langs(&self.options.subs_langs),
            cc_summary: summarize_langs(&self.options.cc_langs),
            embed_chapters: self.options.embed_chapters,
            embed_cover: self.options.embed_cover,
            auto_fonts: self.options.auto_fonts,
            overwrite: self.options.overwrite,
            no_resume: self.options.no_resume,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SseEvent {
    QueueSnapshot {
        queue: Vec<WebJobView>,
        paused: bool,
        next_start_secs: u64,
    },
    JobUpdated {
        job: Box<WebJobView>,
    },
    Log {
        entry: LogEntry,
    },
    ConfigUpdated {
        config: Box<ConfigView>,
    },
    Ping,
}

pub struct WebStateInner {
    pub config: Config,
    pub stored: Config,
    pub episode_cache: HashMap<String, EpisodeInfo>,
    pub queue: Vec<WebJob>,
    pub paused: bool,
    pub auto_paused: bool,
    pub next_start: Option<Instant>,
    pub consecutive_failures: usize,
    pub next_job_id: u64,
    /// Cancel triggers of the running jobs, by job ID.
    pub active_cancels: HashMap<u64, watch::Sender<bool>>,
    pub logs: VecDeque<LogEntry>,
    pub next_log_id: u64,
}

impl WebStateInner {
    pub fn next_start_secs(&self) -> u64 {
        let Some(target) = self.next_start else {
            return 0;
        };
        let now = Instant::now();
        if target <= now {
            0
        } else {
            let rem = target - now;
            rem.as_secs() + u64::from(rem.subsec_nanos() > 0)
        }
    }

    pub fn queue_snapshot_event(&self) -> SseEvent {
        SseEvent::QueueSnapshot {
            queue: self.queue.iter().map(WebJob::to_view).collect(),
            paused: self.paused,
            next_start_secs: self.next_start_secs(),
        }
    }

    pub fn active_queued_episode_ids(&self) -> HashSet<String> {
        let mut set = HashSet::new();
        for job in &self.queue {
            if job.status.is_active() {
                set.insert(job.episode.id.clone());
                for id in job.episode.all_ids() {
                    set.insert(id);
                }
            }
        }
        set
    }

    pub fn push_log_entry(&mut self, level: &str, message: impl Into<String>) -> LogEntry {
        let id = self.next_log_id;
        self.next_log_id += 1;
        let entry = LogEntry {
            id,
            ts: now_hh_mm_ss(),
            level: level.to_string(),
            message: message.into(),
        };
        self.logs.push_back(entry.clone());
        while self.logs.len() > MAX_LOG_ENTRIES {
            self.logs.pop_front();
        }
        entry
    }
}

pub struct WebState {
    pub inner: Mutex<WebStateInner>,
    pub runtime: Mutex<RuntimeCache>,
    pub config_path: PathBuf,
    pub initial_url: Option<String>,
    pub notify: Notify,
    pub events_tx: broadcast::Sender<SseEvent>,
    shutdown_tx: watch::Sender<bool>,
}

impl WebState {
    pub fn new(config: Config, config_path: PathBuf, initial_url: Option<String>) -> Arc<Self> {
        let stored = Config::load(&config_path).unwrap_or_else(|_| config.clone());
        let (events_tx, _) = broadcast::channel(SSE_CHANNEL_CAPACITY);
        let (shutdown_tx, _) = watch::channel(false);

        Arc::new(Self {
            inner: Mutex::new(WebStateInner {
                config,
                stored,
                episode_cache: HashMap::new(),
                queue: Vec::new(),
                paused: false,
                auto_paused: false,
                next_start: None,
                consecutive_failures: 0,
                next_job_id: 1,
                active_cancels: HashMap::new(),
                logs: VecDeque::with_capacity(MAX_LOG_ENTRIES),
                next_log_id: 1,
            }),
            runtime: Mutex::new(RuntimeCache::default()),
            config_path,
            initial_url,
            notify: Notify::new(),
            events_tx,
            shutdown_tx,
        })
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<SseEvent> {
        self.events_tx.subscribe()
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn broadcast(&self, event: SseEvent) {
        let _ = self.events_tx.send(event);
    }

    pub async fn log(&self, level: &str, message: impl Into<String>) {
        let entry = {
            let mut inner = self.inner.lock().await;
            inner.push_log_entry(level, message)
        };
        self.broadcast(SseEvent::Log { entry });
    }

    pub async fn config_snapshot(&self) -> Config {
        self.inner.lock().await.config.clone()
    }

    pub async fn cache_episode(&self, ep: EpisodeInfo) {
        if ep.id.trim().is_empty() {
            return;
        }
        let mut inner = self.inner.lock().await;
        inner.episode_cache.insert(ep.id.clone(), ep);
    }

    pub async fn cached_client(&self) -> Result<CrunchyrollClient> {
        let config = self.config_snapshot().await;
        let mut runtime = self.runtime.lock().await;
        runtime.client(&config)
    }

    pub async fn cached_device(&self) -> Result<Device> {
        let config = self.config_snapshot().await;
        let mut runtime = self.runtime.lock().await;
        runtime.device(&config)
    }

    /// Cancels all running downloads and signals the background queue
    /// worker to stop gracefully.
    pub async fn cancel_active(&self) {
        let _ = self.shutdown_tx.send(true);
        let cancel_txs: Vec<_> = {
            let mut inner = self.inner.lock().await;
            for job in &mut inner.queue {
                if job.status == JobStatus::Running {
                    job.status = JobStatus::Cancelling;
                    job.stage = "Cancelling...".to_string();
                }
            }
            inner.active_cancels.values().cloned().collect()
        };
        for tx in cancel_txs {
            let _ = tx.send(true);
        }
        self.notify.notify_waiters();
    }
}

/// Background queue worker. Processes up to `parallel_episodes` episodes at a
/// time in queue order, honoring `download_delay`, releasing active playback streams on cancel,
/// and auto-pausing on fatal/repeated errors.
pub async fn run_queue_worker(state: Arc<WebState>) {
    struct RunJob {
        job_id: u64,
        episode: EpisodeInfo,
        options: ResolvedJobOptions,
        config: Config,
        cancel_rx: watch::Receiver<bool>,
        title: String,
    }

    enum NextAction {
        WaitForNotify,
        SleepUntil(Instant),
        Run(Box<RunJob>),
    }

    fn start_job_locked(inner: &mut WebStateInner, idx: usize) -> NextAction {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let config = inner.config.clone();
        if config.parallel_episodes > 1 {
            // Nothing has to finish before the next start, so the delay has to
            // separate the starts as well.
            let delay = config.download_delay().unwrap_or(Duration::ZERO);
            inner.next_start = (!delay.is_zero()).then(|| Instant::now() + delay);
        }
        let job = &mut inner.queue[idx];
        inner.active_cancels.insert(job.id, cancel_tx);
        job.status = JobStatus::Running;
        job.stage = "Starting...".to_string();
        job.cooldown = 0;
        job.tracks.clear();
        job.output = None;
        job.error = None;
        job.missing_fonts.clear();
        let title = job.display_title();
        NextAction::Run(Box::new(RunJob {
            job_id: job.id,
            episode: job.episode.clone(),
            options: job.options.clone(),
            config,
            cancel_rx,
            title,
        }))
    }

    let mut shutdown_rx = state.subscribe_shutdown();
    let mut running = JoinSet::new();

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let action = {
            let mut inner = state.inner.lock().await;
            if *shutdown_rx.borrow() {
                break;
            }
            let limit = inner
                .config
                .parallel_episodes
                .clamp(1, MAX_PARALLEL_EPISODES);
            if inner.paused || running.len() >= limit {
                NextAction::WaitForNotify
            } else if let Some(idx) = inner
                .queue
                .iter()
                .position(|j| j.status == JobStatus::Waiting)
            {
                if let Some(target) = inner.next_start {
                    if Instant::now() < target {
                        NextAction::SleepUntil(target)
                    } else {
                        inner.next_start = None;
                        start_job_locked(&mut inner, idx)
                    }
                } else {
                    start_job_locked(&mut inner, idx)
                }
            } else {
                NextAction::WaitForNotify
            }
        };

        match action {
            NextAction::WaitForNotify => {
                tokio::select! {
                    _ = state.notify.notified() => {}
                    Some(_) = running.join_next() => {}
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            NextAction::SleepUntil(target) => {
                let dur = target.saturating_duration_since(Instant::now());
                tokio::select! {
                    _ = tokio::time::sleep(dur) => {}
                    _ = state.notify.notified() => {}
                    Some(_) = running.join_next() => {}
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            NextAction::Run(run_job) => {
                let RunJob {
                    job_id,
                    episode,
                    options,
                    config,
                    cancel_rx,
                    title,
                } = *run_job;
                let snapshot = state.inner.lock().await.queue_snapshot_event();
                state.broadcast(snapshot);
                state
                    .log("info", format!("Starting download: {title}"))
                    .await;

                let state = Arc::clone(&state);
                running.spawn(async move {
                    execute_job(&state, job_id, episode, options, config, cancel_rx).await;
                });
            }
        }
    }

    // Running downloads were cancelled; let them release their streams.
    while running.join_next().await.is_some() {}
}

async fn execute_job(
    state: &Arc<WebState>,
    job_id: u64,
    episode: EpisodeInfo,
    options: ResolvedJobOptions,
    config: Config,
    cancel_rx: watch::Receiver<bool>,
) {
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<DownloadEvent>();

    let setup_result: Result<DownloadEngine> = async {
        let ffmpeg = mux::resolve_ffmpeg(&config)?;
        let dl_opts = options.to_download_options(&config, ffmpeg, cancel_rx, ev_tx)?;
        let (client, device) = {
            let mut runtime = state.runtime.lock().await;
            let client = runtime.client(&config)?;
            let device = runtime.device(&config)?;
            (client, device)
        };
        DownloadEngine::with_client_and_device(client, device, dl_opts)
    }
    .await;

    let engine = match setup_result {
        Ok(engine) => engine,
        Err(err) => {
            finalize_job_failure(state, job_id, err, &config).await;
            return;
        }
    };

    let ev_state = Arc::clone(state);
    let event_task = tokio::spawn(async move {
        let mut flush_at: Option<Instant> = None;
        loop {
            let flush = async {
                match flush_at {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                // Checked first so a busy download cannot starve the updates.
                biased;
                () = flush => {
                    flush_at = None;
                    broadcast_job(&ev_state, job_id).await;
                }
                ev = ev_rx.recv() => {
                    let Some(ev) = ev else { break };
                    let is_progress = matches!(ev, DownloadEvent::Progress { .. });
                    handle_download_event(&ev_state, job_id, ev).await;
                    if is_progress && flush_at.is_none() {
                        flush_at = Some(Instant::now() + PROGRESS_BROADCAST_INTERVAL);
                    }
                }
            }
        }
    });

    let outcome = engine.download_episode(episode).await;
    drop(engine);
    let _ = event_task.await;

    match outcome {
        Ok(downloaded) => {
            let delay = config.download_delay().unwrap_or(Duration::ZERO);
            let (job_view, snapshot, log_msg) = {
                let mut inner = state.inner.lock().await;
                inner.active_cancels.remove(&job_id);
                inner.consecutive_failures = 0;
                if !downloaded {
                    // Nothing was requested, so the next one need not wait.
                    inner.next_start = None;
                } else if !delay.is_zero() {
                    inner.next_start = Some(Instant::now() + delay);
                }
                let mut updated = None;
                let mut msg = String::new();
                if let Some(job) = inner.queue.iter_mut().find(|j| j.id == job_id) {
                    job.status = if downloaded {
                        JobStatus::Done
                    } else {
                        JobStatus::Skipped
                    };
                    job.stage = if downloaded {
                        "Completed".to_string()
                    } else {
                        "Skipped (already downloaded)".to_string()
                    };
                    job.cooldown = 0;
                    job.error = None;
                    msg = if downloaded {
                        format!(
                            "Finished: {}{}",
                            job.display_title(),
                            job.output
                                .as_deref()
                                .map(|o| format!(" -> {o}"))
                                .unwrap_or_default()
                        )
                    } else {
                        format!("Skipped (already downloaded): {}", job.display_title())
                    };
                    updated = Some(job.to_view());
                }
                (updated, inner.queue_snapshot_event(), msg)
            };
            if let Some(job) = job_view {
                state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
            }
            state.broadcast(snapshot);
            if !log_msg.is_empty() {
                state.log("info", log_msg).await;
            }
        }
        Err(CrdlError::Cancelled) => {
            let (job_view, snapshot, title) = {
                let mut inner = state.inner.lock().await;
                inner.active_cancels.remove(&job_id);
                let mut updated = None;
                let mut title = String::new();
                if let Some(job) = inner.queue.iter_mut().find(|j| j.id == job_id) {
                    job.status = JobStatus::Cancelled;
                    job.stage = "Cancelled".to_string();
                    job.cooldown = 0;
                    job.error = None;
                    title = job.display_title();
                    updated = Some(job.to_view());
                }
                (updated, inner.queue_snapshot_event(), title)
            };
            if let Some(job) = job_view {
                state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
            }
            state.broadcast(snapshot);
            if !title.is_empty() {
                state.log("warn", format!("Cancelled: {title}")).await;
            }
        }
        Err(err) => {
            finalize_job_failure(state, job_id, err, &config).await;
        }
    }
}

async fn finalize_job_failure(state: &Arc<WebState>, job_id: u64, err: CrdlError, config: &Config) {
    let delay = config.download_delay().unwrap_or(Duration::ZERO);
    let err_msg = err.to_string();
    let aborts = err.aborts_batch();

    let (job_view, snapshot, title, did_auto_pause) = {
        let mut inner = state.inner.lock().await;
        inner.active_cancels.remove(&job_id);
        inner.consecutive_failures += 1;
        let auto_pause = aborts || inner.consecutive_failures >= MAX_CONSECUTIVE_FAILURES;
        if auto_pause {
            inner.paused = true;
            inner.auto_paused = true;
        }
        if !delay.is_zero() {
            inner.next_start = Some(Instant::now() + delay);
        }
        let mut updated = None;
        let mut title = String::new();
        if let Some(job) = inner.queue.iter_mut().find(|j| j.id == job_id) {
            job.status = JobStatus::Failed;
            job.stage = "Failed".to_string();
            job.cooldown = 0;
            job.error = Some(err_msg.clone());
            title = job.display_title();
            updated = Some(job.to_view());
        }
        (updated, inner.queue_snapshot_event(), title, auto_pause)
    };

    if let Some(job) = job_view {
        state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
    }
    state.broadcast(snapshot);
    state
        .log("error", format!("Failed: {title}: {err_msg}"))
        .await;
    if did_auto_pause {
        state
            .log(
                "warn",
                "Queue auto-paused after fatal or repeated failures. Fix the issue and resume or retry.",
            )
            .await;
    }
}

async fn broadcast_job(state: &Arc<WebState>, job_id: u64) {
    let view = {
        let inner = state.inner.lock().await;
        inner
            .queue
            .iter()
            .find(|j| j.id == job_id)
            .map(WebJob::to_view)
    };
    if let Some(job) = view {
        state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
    }
}

async fn handle_download_event(state: &Arc<WebState>, job_id: u64, event: DownloadEvent) {
    match event {
        DownloadEvent::Log(msg) => {
            let level = classify_log_level(&msg);
            state.log(level, msg).await;
        }
        DownloadEvent::EpisodeStarted { .. } => {
            let updated = {
                let mut inner = state.inner.lock().await;
                inner.queue.iter_mut().find(|j| j.id == job_id).map(|job| {
                    job.stage = "Preparing...".to_string();
                    job.cooldown = 0;
                    job.to_view()
                })
            };
            if let Some(job) = updated {
                state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
            }
        }
        DownloadEvent::Stage { stage, .. } => {
            let updated = {
                let mut inner = state.inner.lock().await;
                inner.queue.iter_mut().find(|j| j.id == job_id).map(|job| {
                    job.stage = stage;
                    job.cooldown = 0;
                    job.to_view()
                })
            };
            if let Some(job) = updated {
                state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
            }
        }
        DownloadEvent::Cooldown { remaining_secs, .. } => {
            let updated = {
                let mut inner = state.inner.lock().await;
                inner.queue.iter_mut().find(|j| j.id == job_id).map(|job| {
                    job.cooldown = remaining_secs;
                    job.to_view()
                })
            };
            if let Some(job) = updated {
                state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
            }
        }
        DownloadEvent::TracksPlanned { tracks } => {
            {
                let mut inner = state.inner.lock().await;
                if let Some(job) = inner.queue.iter_mut().find(|j| j.id == job_id) {
                    job.plan_tracks(tracks);
                }
            }
            broadcast_job(state, job_id).await;
        }
        DownloadEvent::TrackStatus { key, status } => {
            {
                let mut inner = state.inner.lock().await;
                let job = inner.queue.iter_mut().find(|j| j.id == job_id);
                if let Some(track) =
                    job.and_then(|job| job.tracks.iter_mut().find(|t| t.key == key))
                {
                    track.status = status;
                    track.bytes_per_sec = 0.0;
                }
            }
            broadcast_job(state, job_id).await;
        }
        // Broadcast by the caller, at a limited rate.
        DownloadEvent::Progress {
            key,
            done,
            total,
            bytes_done,
            bytes_per_sec,
            ..
        } => {
            let mut inner = state.inner.lock().await;
            let job = inner.queue.iter_mut().find(|j| j.id == job_id);
            if let Some(track) = job.and_then(|job| job.tracks.iter_mut().find(|t| t.key == key)) {
                track.done = done;
                track.total = total;
                track.bytes_done = bytes_done;
                track.bytes_per_sec = bytes_per_sec;
            }
        }
        DownloadEvent::EpisodeFinished {
            output,
            skipped,
            missing_fonts,
            ..
        } => {
            let updated = {
                let mut inner = state.inner.lock().await;
                inner.queue.iter_mut().find(|j| j.id == job_id).map(|job| {
                    job.output = Some(output);
                    job.missing_fonts = missing_fonts;
                    job.cooldown = 0;
                    if skipped {
                        job.stage = "Skipped (already downloaded)".to_string();
                    }
                    job.to_view()
                })
            };
            if let Some(job) = updated {
                state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
            }
        }
        DownloadEvent::EpisodeFailed { error, .. } => {
            let updated = {
                let mut inner = state.inner.lock().await;
                inner.queue.iter_mut().find(|j| j.id == job_id).map(|job| {
                    job.error = Some(error);
                    job.cooldown = 0;
                    job.to_view()
                })
            };
            if let Some(job) = updated {
                state.broadcast(SseEvent::JobUpdated { job: Box::new(job) });
            }
        }
    }
}

fn classify_log_level(msg: &str) -> &'static str {
    let lower = msg.trim_start().to_ascii_lowercase();
    if lower.starts_with("error:") || lower.starts_with("failed:") {
        "error"
    } else if lower.starts_with("warning:")
        || lower.starts_with("warn:")
        || lower.contains("rate/stream limit")
        || lower.contains("not available")
    {
        "warn"
    } else {
        "info"
    }
}

pub fn now_hh_mm_ss() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

pub fn summarize_langs(langs: &[String]) -> String {
    if langs.is_empty() {
        "none".to_string()
    } else if contains_all(langs) {
        "ALL".to_string()
    } else {
        langs.join(", ")
    }
}

pub fn clean_lang_vec(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        for part in item.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                continue;
            }
            if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(trimmed)) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

pub fn non_empty_trimmed(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn normalize_metadata_locale(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "en" | "english" => "en-US".to_string(),
        "de" | "german" => "de-DE".to_string(),
        _ => trimmed.to_string(),
    }
}

pub fn resolve_template_preset(template: &str) -> &str {
    match template.trim().to_ascii_lowercase().as_str() {
        "" | "default" => DEFAULT_OUTPUT_TEMPLATE,
        "jellyfin" | "plex" => MEDIA_SERVER_OUTPUT_TEMPLATE,
        "short" => SHORT_OUTPUT_TEMPLATE,
        _ => template.trim(),
    }
}

pub fn validate_output_template(template: &str) -> Result<()> {
    let resolved = resolve_template_preset(template);
    let sample = OutputMeta {
        series: "Solo Leveling",
        season: 1,
        season_title: clean_season_title("Solo Leveling"),
        episode: EpisodeNumber::from(1),
        title: "I'm Used to It",
        series_id: "GDKHZEJ0K",
        season_id: "GR19V7816",
        episode_id: "GE001",
        quality: "1080p",
        filename_chars: FilenameChars::Native,
    };
    render_output_template(resolved, &sample).map(|_| ())
}

pub fn parse_video_codec(raw: &str) -> Result<VideoCodec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(VideoCodec::Auto);
    }
    VideoCodec::from_str(trimmed, true).map_err(|_| {
        CrdlError::InvalidInput(format!(
            "Invalid video_codec '{trimmed}' (allowed: auto, avc, h264, hevc, h265, av1)"
        ))
    })
}

pub fn parse_track_name_lang(raw: &str) -> Result<TrackNameLang> {
    let trimmed = raw.trim();
    TrackNameLang::from_str(trimmed, true).map_err(|_| {
        CrdlError::InvalidInput(format!(
            "Invalid track_name_lang '{trimmed}' (allowed: english, german, native)"
        ))
    })
}

pub fn parse_different_cuts(raw: &str) -> Result<DifferentCuts> {
    let trimmed = raw.trim();
    DifferentCuts::from_str(trimmed, true).map_err(|_| {
        CrdlError::InvalidInput(format!(
            "Invalid different_cuts '{trimmed}' (allowed: separate, skip)"
        ))
    })
}

pub fn parse_filename_chars(raw: &str) -> Result<FilenameChars> {
    let trimmed = raw.trim();
    FilenameChars::from_str(trimmed, true).map_err(|_| {
        CrdlError::InvalidInput(format!(
            "Invalid filename_chars '{trimmed}' (allowed: native, windows)"
        ))
    })
}

pub fn sanitize_upload_filename(raw: &str, kind: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(['.', '_']);
    if cleaned.is_empty() {
        match kind {
            "wvd" => "device.wvd".to_string(),
            "client_id" => "client_id.bin".to_string(),
            "private_key" => "private_key.pem".to_string(),
            _ => "attachment.bin".to_string(),
        }
    } else {
        cleaned.chars().take(120).collect()
    }
}

pub fn clean_etp_rt(raw: &str) -> String {
    let mut s = raw.trim();
    if s.len() >= 7 && s[..7].eq_ignore_ascii_case("etp_rt=") {
        s = s[7..].trim();
    }
    if let Some(before_semi) = s.split(';').next() {
        s = before_semi.trim();
    }
    s.to_string()
}

pub fn parse_optional_episode_number(raw: Option<&str>) -> Result<EpisodeNumber> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => EpisodeNumber::from_str(s),
        None => Ok(EpisodeNumber::from(1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(key: &str, bandwidth: u64, done: u64, total: u64) -> PlannedTrack {
        PlannedTrack {
            key: key.into(),
            name: key.into(),
            bandwidth,
            done,
            total,
            bytes_done: 0,
        }
    }

    fn job() -> WebJob {
        let config = Config::default();
        WebJob {
            id: 1,
            episode: EpisodeInfo::default(),
            options: ResolvedJobOptions::from_enqueue(&EnqueueOptions::default(), &config).unwrap(),
            status: JobStatus::Running,
            stage: String::new(),
            cooldown: 0,
            tracks: Vec::new(),
            output: None,
            error: None,
            missing_fonts: Vec::new(),
        }
    }

    #[test]
    fn default_output_dir_is_shown_as_absolute_path() {
        let cwd = std::env::current_dir().unwrap().display().to_string();
        let mut config = Config::default();
        let view = ConfigView::from_config(&config);
        assert_eq!(view.output_dir, ".");
        assert_eq!(view.resolved_output_dir, cwd);
        assert_eq!(view.default_output_dir, cwd);

        config.output_dir = "/media/anime".into();
        let view = ConfigView::from_config(&config);
        assert_eq!(view.resolved_output_dir, "/media/anime");
        assert_eq!(view.default_output_dir, cwd);
        assert_eq!(
            display_dir(Path::new("./Show/E01.mkv")),
            format!("{cwd}/Show/E01.mkv")
        );
    }

    #[test]
    fn display_title_matches_the_file_name_style() {
        let mut job = job();
        job.episode.series_title = "Solo Leveling".into();
        job.episode.season_number = 1;
        job.episode.episode_number = "6".parse().unwrap();
        job.episode.title = "The Real Hunt Begins".into();
        assert_eq!(
            job.display_title(),
            "Solo Leveling - S01E06 - The Real Hunt Begins"
        );
        job.episode.title.clear();
        assert_eq!(job.display_title(), "Solo Leveling - S01E06");
    }

    #[test]
    fn planned_tracks_keep_order_and_weight_the_overall_progress() {
        let mut job = job();
        job.plan_tracks(vec![
            plan("video", 0, 0, 0),
            plan("audio-0", 0, 0, 0),
            plan("audio-1", 0, 0, 0),
        ]);
        assert_eq!(job.to_view().overall_progress, None);

        job.plan_tracks(vec![
            plan("video", 8000, 0, 100),
            plan("audio-0", 1000, 100, 100),
            plan("audio-1", 1000, 50, 100),
        ]);
        let view = job.to_view();
        let keys: Vec<&str> = view.tracks.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, ["video", "audio-0", "audio-1"]);
        assert!((view.overall_progress.unwrap() - 0.15).abs() < 1e-9);

        // A retry announces the languages again before the manifests are known.
        job.plan_tracks(vec![
            plan("video", 0, 0, 0),
            plan("audio-0", 0, 0, 0),
            plan("audio-1", 0, 0, 0),
        ]);
        assert!((job.to_view().overall_progress.unwrap() - 0.15).abs() < 1e-9);
    }
}

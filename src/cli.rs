use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use futures::{stream, StreamExt};

use crate::{
    api::{ContentRef, CrunchyrollClient},
    archive::{find_mkv_files, probe_mkv, resolve_ffprobe, Archive, ArchiveEntry},
    auth,
    config::{default_config_path, Config},
    download::{self, DownloadEngine, DownloadOptions, Selection},
    error::{CrdlError, Result},
    manifest::VideoCodec,
    mux,
    util::{
        find_in_path, parse_languages, DifferentCuts, EpisodeSpec, FilenameChars, SeasonSpec,
        TrackNameLang,
    },
    web::{self, WebOptions},
    widevine,
};

#[derive(Debug, Parser)]
#[command(
    name = "crdl",
    version,
    about = "Crunchyroll downloader with native Widevine L3 (Rust), CLI and Web UI",
    long_about = "Downloads Crunchyroll videos as MKV using your own account (etp_rt cookie) and your own \
Widevine L3 device (.wvd or client_id.bin + private_key.pem). \
Playback and license sessions run strictly sequentially with cooldown/backoff on \
TOO_MANY_ACTIVE_STREAMS and HTTP 429."
)]
pub struct Cli {
    /// Path to the configuration file (default: ~/.config/crdl-rs/config.toml).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Crunchyroll etp_rt cookie (overrides config and CRUNCHYROLL_ETP_RT).
    #[arg(long, global = true, value_name = "COOKIE")]
    pub etp_rt: Option<String>,

    /// Path to a Widevine .wvd file (v1/v2).
    #[arg(long, global = true, value_name = "PATH")]
    pub wvd: Option<PathBuf>,

    /// Path to client_id.bin (alternative to --wvd).
    #[arg(long, global = true, value_name = "PATH")]
    pub client_id: Option<PathBuf>,

    /// Path to private_key.pem (alternative to --wvd).
    #[arg(long, global = true, value_name = "PATH")]
    pub private_key: Option<PathBuf>,

    /// Crunchyroll web API base URL (default: https://www.crunchyroll.com).
    #[arg(long, global = true, value_name = "URL")]
    pub api_base_url: Option<String>,

    /// Language of series, season and episode titles, e.g. `en-US` or `de-DE`.
    #[arg(long, global = true, value_name = "LANG")]
    pub metadata_lang: Option<String>,

    /// Verbose debug output (including manifest content).
    #[arg(long, global = true)]
    pub verbose: bool,

    /// Suppresses progress and log output (errors stay visible).
    #[arg(long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    /// Saves loaded MPD manifests under <output_dir>/.crdl-rs-debug/.
    #[arg(long, global = true)]
    pub debug_manifest: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)] // Clap argument structs are inline on purpose.
pub enum Command {
    /// Saves and verifies the etp_rt cookie (and optionally the Widevine device).
    Auth(AuthArgs),
    /// Shows available audio/subtitle/CC languages without a playback session.
    List(ListArgs),
    /// Downloads an episode, a season or a whole series as MKV.
    Download(DownloadArgs),
    /// Starts the local Web UI (search, browse, queue, archive, settings).
    Web(WebArgs),
    /// Registers existing MKV files created by crdl, so that renamed or moved
    /// episodes are recognized and not downloaded again.
    Import(ImportArgs),
    /// Verifies config, credentials, Widevine device, FFmpeg, FFprobe, output directory, and archive.
    Doctor(DoctorArgs),
    /// Searches the Crunchyroll catalog for series and episodes.
    Search(SearchArgs),
    /// Shows the path and selected settings of the configuration (without secrets).
    Config(ConfigArgs),
}

#[derive(Debug, Args)]
pub struct AuthArgs {
    /// Do not verify the cookie against the token endpoint (save only).
    #[arg(long)]
    pub no_verify: bool,
}

#[derive(Debug, Args, Clone, Default)]
pub struct SelectionArgs {
    /// Season number or range for series URLs, e.g. 2 or 1,3-4 (default: 1).
    #[arg(long, value_name = "SPEC")]
    pub season: Option<SeasonSpec>,
    /// Process all seasons of the series.
    #[arg(long, conflicts_with = "season")]
    pub all_seasons: bool,
    /// Episode number or range, e.g. 5, 7.5 or 1-12,15.
    #[arg(long, value_name = "SPEC")]
    pub episode: Option<EpisodeSpec>,
}

impl SelectionArgs {
    pub fn to_selection(&self) -> Selection {
        Selection {
            season: self.season.clone(),
            all_seasons: self.all_seasons,
            episode: self.episode.clone(),
        }
    }
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Series or episode URL.
    pub url: String,
    #[command(flatten)]
    pub selection: SelectionArgs,
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Series or episode URL (omitted with --file or --web).
    pub url: Option<String>,

    /// Text file with one URL per line (whitespace and # comments allowed).
    #[arg(long, value_name = "FILE")]
    pub file: Option<PathBuf>,

    #[command(flatten)]
    pub selection: SelectionArgs,

    /// Audio languages, comma-separated, e.g. `ja-JP,de-DE` or `ALL`.
    #[arg(long, value_name = "LANG[,LANG...]", value_delimiter = ',')]
    pub audio_lang: Option<Vec<String>>,

    /// Subtitle languages, comma-separated, e.g. `de-DE,en-US` or `ALL`.
    #[arg(long, value_name = "LANG[,LANG...]", value_delimiter = ',')]
    pub subs_lang: Option<Vec<String>>,

    /// Closed caption languages, comma-separated, e.g. `en-US` or `ALL`.
    #[arg(long, value_name = "LANG[,LANG...]", value_delimiter = ',')]
    pub cc_lang: Option<Vec<String>>,

    /// Main language for audio and subtitles; marked as default and sorted first.
    #[arg(long, value_name = "LANG")]
    pub main_lang: Option<String>,

    /// Main audio language (audio only); `--main-lang` takes precedence.
    #[arg(long, value_name = "LANG")]
    pub main_audio_lang: Option<String>,

    /// Main subtitle language (subtitles only); `--main-lang` takes precedence.
    #[arg(long, value_name = "LANG")]
    pub main_subs_lang: Option<String>,

    /// Language of the audio/subtitle track names in the MKV (default from config: english).
    #[arg(long, value_enum, value_name = "LANG")]
    pub track_name_lang: Option<TrackNameLang>,

    /// Characters replaced in file names: only those this system forbids, or
    /// everything that causes problems on Windows, FAT or exFAT (default from
    /// config: native).
    #[arg(long, value_enum, value_name = "MODE")]
    pub filename_chars: Option<FilenameChars>,

    /// Dubs whose version of the episode is cut differently: save them as a
    /// separate file with their own picture, or skip them (default from config:
    /// separate).
    #[arg(long, value_enum, value_name = "MODE")]
    pub different_cuts: Option<DifferentCuts>,

    /// Video quality: e.g. 1080p, 720p, best, worst.
    #[arg(long, value_name = "QUALITY")]
    pub video_quality: Option<String>,

    /// Preferred video codec: auto, avc (h264), hevc (h265), or av1.
    #[arg(long, value_enum, value_name = "CODEC")]
    pub video_codec: Option<VideoCodec>,

    /// Audio quality: e.g. 192k, 128k, best, worst.
    #[arg(long, value_name = "QUALITY")]
    pub audio_quality: Option<String>,

    /// Do not embed skip-event chapters (opening/ending/recap/preview) into the MKV.
    #[arg(long)]
    pub no_chapters: bool,

    /// Embed the episode thumbnail as cover art in the MKV.
    #[arg(long, conflicts_with = "no_embed_cover")]
    pub embed_cover: bool,

    /// Do not embed cover art in the MKV.
    #[arg(long)]
    pub no_embed_cover: bool,

    /// Automatically discover and attach local fonts referenced by ASS subtitles.
    #[arg(long)]
    pub auto_fonts: bool,

    /// `default` (`jellyfin`/`plex`), `short`, or a custom output template, e.g. `{series}/Season {season:02}/{series} - S{season:02}E{episode:02} - {title}.mkv`.
    #[arg(long, value_name = "TEMPLATE")]
    pub output_template: Option<String>,

    /// Output directory (default: current directory).
    #[arg(long, value_name = "DIR")]
    pub output_dir: Option<PathBuf>,

    /// Additional attachment (e.g. font for ASS subtitles), may be repeated.
    #[arg(long = "attachment", value_name = "FILE")]
    pub attachments: Vec<PathBuf>,

    /// Minimum delay between episodes, e.g. `30s` or `2m`.
    #[arg(long, value_name = "DURATION")]
    pub download_delay: Option<String>,

    /// Cooldown for TOO_MANY_ACTIVE_STREAMS/HTTP 429, e.g. `60s`.
    #[arg(long, value_name = "DURATION")]
    pub cooldown: Option<String>,

    /// Maximum retries after rate/stream limits or segment errors.
    #[arg(long, value_name = "N")]
    pub max_retries: Option<u32>,

    /// Parallel segment workers within a track (1-12, default: 10).
    #[arg(long, value_name = "N")]
    pub workers: Option<usize>,

    /// Video/audio tracks downloaded at the same time (1-8, default: 3).
    #[arg(long, value_name = "N")]
    pub parallel_tracks: Option<usize>,

    /// Skip output files that already exist (default from config: on).
    #[arg(long, conflicts_with = "no_resume")]
    pub resume: bool,

    /// Do not skip existing output files; discard resume state.
    #[arg(long)]
    pub no_resume: bool,

    /// Overwrite existing output files and discard resume state.
    #[arg(long)]
    pub overwrite: bool,

    /// Only list available languages (like `crdl list`), do not start a download.
    #[arg(long)]
    pub dry_run: bool,

    /// Like --dry-run: metadata only, no playback/license request.
    #[arg(long)]
    pub list_tracks: bool,

    /// Start the local Web UI (optionally with a prefilled URL).
    #[arg(long)]
    pub web: bool,
}

#[derive(Debug, Args)]
pub struct WebArgs {
    /// Optional series or episode URL that is loaded directly.
    pub url: Option<String>,

    /// Bind address (default: 127.0.0.1; use 0.0.0.0 for LAN access).
    #[arg(
        long,
        env = "CRDL_HOST",
        default_value = "127.0.0.1",
        value_name = "HOST"
    )]
    pub host: String,

    /// Port to listen on (default: 8787; 0 picks a random free port).
    #[arg(long, env = "CRDL_PORT", default_value_t = 8787, value_name = "PORT")]
    pub port: u16,

    /// Open the Web UI in the default browser after starting (off by default,
    /// so headless servers and containers never try to launch one).
    #[arg(long, env = "CRDL_OPEN_BROWSER")]
    pub open: bool,

    /// Deprecated: the browser is no longer opened unless `--open` is given.
    #[arg(long, hide = true)]
    pub no_open: bool,
}

#[derive(Debug, Args)]
pub struct ImportArgs {
    /// Directory to search recursively (default: configured output directory).
    pub dir: Option<PathBuf>,
    /// Output directory whose archive will be updated (default: configured output directory).
    #[arg(long, value_name = "DIR")]
    pub output_dir: Option<PathBuf>,
    /// Re-probe and re-import files that are already recorded in the archive.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Skip online verification of the etp_rt cookie.
    #[arg(long)]
    pub offline: bool,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Search query text.
    pub query: String,
    /// Maximum number of results to request per category.
    #[arg(long, default_value_t = 10)]
    pub limit: usize,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigAction,
}

#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    /// Prints the path of the configuration file.
    Path,
    /// Shows the current settings (cookie and key contents are not printed).
    Show,
}

pub fn config_path(cli: &Cli) -> PathBuf {
    cli.config.clone().unwrap_or_else(default_config_path)
}

/// Loads the config and applies environment variables and global CLI overrides.
pub fn load_effective_config(cli: &Cli, path: &Path) -> Result<Config> {
    let mut config = Config::load(path)?;
    config.apply_env();

    if let Some(cookie) = &cli.etp_rt {
        config.etp_rt = cookie.trim().to_string();
    }
    if let Some(wvd) = &cli.wvd {
        config.wvd = wvd.to_string_lossy().to_string();
    }
    if let Some(cid) = &cli.client_id {
        config.client_id = cid.to_string_lossy().to_string();
        if cli.wvd.is_none() && cli.private_key.is_none() {
            // An explicit raw file should not be shadowed by the configured .wvd
            // once the private key is set as well/follows.
        }
    }
    if let Some(key) = &cli.private_key {
        config.private_key = key.to_string_lossy().to_string();
    }
    if cli.wvd.is_none() && (cli.client_id.is_some() || cli.private_key.is_some()) {
        config.wvd.clear();
    }
    if let Some(base) = &cli.api_base_url {
        config.api_base_url = base.trim().to_string();
    }
    if let Some(lang) = &cli.metadata_lang {
        config.metadata_lang = lang.trim().to_string();
    }
    Ok(config)
}

/// Applies download-specific CLI overrides to a config copy.
/// Important: track and main language values are only set if flags were
/// actually passed; the main language precedence is:
/// `--main-lang` > `--main-audio-lang`/`--main-subs-lang` > Config.
pub fn apply_download_overrides(config: &mut Config, args: &DownloadArgs) {
    if let Some(audio) = &args.audio_lang {
        config.audio_lang = join_langs(audio);
    }
    if let Some(subs) = &args.subs_lang {
        config.subs_lang = join_langs(subs);
    }
    if let Some(cc) = &args.cc_lang {
        config.cc_lang = join_langs(cc);
    }

    let old_audio = config.effective_main_audio();
    let old_subs = config.effective_main_subs();
    if let Some(main) = args
        .main_lang
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // --main-lang overrides both language-specific options.
        config.main_language = main.to_string();
        config.main_audio_lang = main.to_string();
        config.main_subs_lang = main.to_string();
    } else if args.main_audio_lang.is_some() || args.main_subs_lang.is_some() {
        let audio = args
            .main_audio_lang
            .clone()
            .or(old_audio)
            .unwrap_or_default();
        let subs = args.main_subs_lang.clone().or(old_subs).unwrap_or_default();
        config.main_language.clear();
        config.main_audio_lang = audio;
        config.main_subs_lang = subs;
    }

    if let Some(lang) = args.track_name_lang {
        config.track_name_lang = lang;
    }
    if let Some(chars) = args.filename_chars {
        config.filename_chars = chars;
    }
    if let Some(cuts) = args.different_cuts {
        config.different_cuts = cuts;
    }
    if let Some(q) = &args.video_quality {
        config.video_quality = q.trim().to_string();
    }
    if let Some(codec) = args.video_codec {
        config.video_codec = codec.as_str().to_string();
    }
    if let Some(q) = &args.audio_quality {
        config.audio_quality = q.trim().to_string();
    }
    if args.no_chapters {
        config.embed_chapters = false;
    }
    if args.embed_cover {
        config.embed_cover = true;
    }
    if args.no_embed_cover {
        config.embed_cover = false;
    }
    if args.auto_fonts {
        config.auto_fonts = true;
    }
    if let Some(t) = &args.output_template {
        config.output_template = t.trim().to_string();
    }
    if let Some(d) = &args.output_dir {
        config.output_dir = d.to_string_lossy().to_string();
    }
    for att in &args.attachments {
        config.attachments.push(att.to_string_lossy().to_string());
    }
    if let Some(delay) = &args.download_delay {
        config.download_delay = delay.trim().to_string();
    }
    if let Some(cooldown) = &args.cooldown {
        config.cooldown = cooldown.trim().to_string();
    }
    if let Some(retries) = args.max_retries {
        config.max_retries = retries;
    }
    if let Some(workers) = args.workers {
        config.workers = workers;
    }
    if let Some(tracks) = args.parallel_tracks {
        config.parallel_tracks = tracks;
    }
    if args.resume {
        config.resume = true;
    }
    if args.no_resume {
        config.resume = false;
    }
}

fn join_langs(values: &[String]) -> String {
    values
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_selection(args: &SelectionArgs) -> Selection {
    args.to_selection()
}

fn collect_urls(url: Option<&str>, file: Option<&Path>) -> Result<Vec<String>> {
    let mut urls = Vec::new();
    if let Some(u) = url {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            urls.push(trimmed.to_string());
        }
    }
    if let Some(path) = file {
        let text = std::fs::read_to_string(path).map_err(|e| {
            CrdlError::InvalidInput(format!("Could not read URL file {}: {e}", path.display()))
        })?;
        for (idx, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let candidate = line.split_whitespace().next().unwrap_or("");
            if candidate.is_empty() || candidate.starts_with('#') {
                continue;
            }
            // Very simple URL check so that typos are reported clearly.
            if !candidate.starts_with("http://") && !candidate.starts_with("https://") {
                return Err(CrdlError::InvalidInput(format!(
                    "{}:{}: not a valid http(s) URL: {candidate}",
                    path.display(),
                    idx + 1
                )));
            }
            urls.push(candidate.to_string());
        }
    }
    Ok(urls)
}

pub async fn run(cli: Cli) -> Result<()> {
    let path = config_path(&cli);
    let config = load_effective_config(&cli, &path)?;
    let quiet = cli.quiet;
    let verbose = cli.verbose;
    let debug_manifest = cli.debug_manifest;
    match &cli.command {
        Command::Auth(auth_args) => run_auth(&cli, &config, &path, auth_args).await,
        Command::Import(import_args) => run_import(&config, import_args).await,
        Command::Doctor(doctor_args) => run_doctor(&config, &path, doctor_args).await,
        Command::Search(search_args) => run_search(&config, search_args).await,
        Command::Config(config_args) => run_config(&config, &path, config_args),
        Command::List(list_args) => {
            let selection = parse_selection(&list_args.selection);
            download::list_tracks(&config, &list_args.url, &selection).await
        }
        Command::Web(web_args) => {
            web::run(
                config,
                path,
                WebOptions {
                    host: web_args.host.clone(),
                    port: web_args.port,
                    open_browser: web_args.open && !web_args.no_open,
                    initial_url: web_args.url.clone(),
                },
            )
            .await
        }
        Command::Download(args) => {
            run_download(config, path, args, quiet, verbose, debug_manifest).await
        }
    }
}

async fn run_auth(cli: &Cli, config: &Config, path: &Path, args: &AuthArgs) -> Result<()> {
    if config.etp_rt.trim().is_empty() {
        return Err(CrdlError::Auth(
            "No etp_rt cookie given. Use `crdl auth --etp-rt <cookie>` or CRUNCHYROLL_ETP_RT."
                .into(),
        ));
    }
    let device_configured = config.wvd_path().is_some()
        || config.client_id_path().is_some()
        || config.private_key_path().is_some();
    if device_configured {
        widevine::load_device(config)?;
    }
    // Only store the credentials and explicit flags, not values that merely
    // come from environment variables.
    let mut stored = Config::load(path)?;
    stored.ensure_device_id();
    let device_id = if !config.device_id.trim().is_empty() {
        config.device_id.as_str()
    } else {
        stored.device_id.as_str()
    };
    if !args.no_verify {
        auth::verify_etp_rt_with_device_id(&config.api_base_url, &config.etp_rt, Some(device_id))
            .await?;
    }
    stored.etp_rt = config.etp_rt.clone();
    stored.wvd = config.wvd.clone();
    stored.client_id = config.client_id.clone();
    stored.private_key = config.private_key.clone();
    if cli.api_base_url.is_some() {
        stored.api_base_url = config.api_base_url.clone();
    }
    if cli.metadata_lang.is_some() {
        stored.metadata_lang = config.metadata_lang.clone();
    }
    stored.save(path)?;
    if args.no_verify {
        println!("etp_rt cookie saved (not verified): {}", path.display());
    } else {
        println!("etp_rt cookie verified and saved: {}", path.display());
    }
    if device_configured {
        println!("Widevine device loaded and valid.");
    }
    Ok(())
}

async fn run_import(config: &Config, args: &ImportArgs) -> Result<()> {
    let output_dir = args
        .output_dir
        .clone()
        .unwrap_or_else(|| config.output_dir_path());
    let dir = args.dir.clone().unwrap_or_else(|| output_dir.clone());
    let ffprobe = resolve_ffprobe(&mux::resolve_ffmpeg(config)?)?;
    let archive = Archive::new(&output_dir);
    let files = find_mkv_files(&dir)?;

    let mut to_probe: Vec<PathBuf> = Vec::new();
    let mut skipped = 0usize;
    for file in files {
        if !args.force && archive.is_taken_by_other(&file, &[])? {
            skipped += 1;
            continue;
        }
        to_probe.push(file);
    }

    let mut probed: Vec<(PathBuf, Result<Option<ArchiveEntry>>)> = stream::iter(to_probe)
        .map(|file| {
            let ffprobe = ffprobe.clone();
            async move {
                let res = probe_mkv(&ffprobe, &file).await;
                (file, res)
            }
        })
        .buffer_unordered(8)
        .collect()
        .await;
    probed.sort_by(|a, b| a.0.cmp(&b.0));

    let (mut imported, mut ignored) = (0usize, 0usize);
    for (file, result) in probed {
        match result {
            Ok(Some(entry)) => {
                archive.record(entry)?;
                imported += 1;
                println!("Imported: {}", file.display());
            }
            Ok(None) => {
                ignored += 1;
                println!("Ignored (no Crunchyroll episode ID): {}", file.display());
            }
            Err(e) => {
                ignored += 1;
                eprintln!("Warning: {e}");
            }
        }
    }
    if skipped > 0 {
        println!(
            "{imported} episode(s) imported, {skipped} already in archive, {ignored} file(s) ignored."
        );
    } else {
        println!("{imported} episode(s) imported, {ignored} file(s) ignored.");
    }
    Ok(())
}

async fn run_doctor(config: &Config, path: &Path, args: &DoctorArgs) -> Result<()> {
    let mut failed = false;

    // 1. Config file
    if path.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match std::fs::metadata(path) {
                Ok(meta) => {
                    let mode = meta.permissions().mode() & 0o777;
                    if !config.etp_rt.trim().is_empty() && (mode & 0o077) != 0 {
                        println!(
                            "[WARN] Config file: {} (permissions {:04o} are looser than 0600)",
                            path.display(),
                            mode
                        );
                    } else {
                        println!("[OK]   Config file: {}", path.display());
                    }
                }
                Err(e) => {
                    println!("[FAIL] Config file: {} ({e})", path.display());
                    failed = true;
                }
            }
        }
        #[cfg(not(unix))]
        {
            println!("[OK]   Config file: {}", path.display());
        }
    } else if !path.exists() {
        println!(
            "[WARN] Config file: {} (does not exist yet; using defaults)",
            path.display()
        );
    } else {
        println!(
            "[FAIL] Config file: {} (exists but is not a regular file)",
            path.display()
        );
        failed = true;
    }

    // 2. etp_rt cookie
    if config.etp_rt.trim().is_empty() {
        println!("[FAIL] etp_rt cookie: not set (run `crdl auth --etp-rt <cookie>`)");
        failed = true;
    } else if args.offline {
        println!("[OK]   etp_rt cookie: set (online verification skipped via --offline)");
    } else {
        let device_id = (!config.device_id.trim().is_empty()).then_some(config.device_id.as_str());
        match auth::verify_etp_rt_with_device_id(&config.api_base_url, &config.etp_rt, device_id)
            .await
        {
            Ok(()) => println!("[OK]   etp_rt cookie: valid"),
            Err(e) => {
                println!("[FAIL] etp_rt cookie: {e}");
                failed = true;
            }
        }
    }

    // 3. Widevine device
    match widevine::load_device(config) {
        Ok(device) => println!(
            "[OK]   Widevine device: loaded (type {}, security level L{})",
            device.device_type, device.security_level
        ),
        Err(e) => {
            println!("[FAIL] Widevine device: {e}");
            failed = true;
        }
    }

    // 4. FFmpeg
    let resolved_ffmpeg = match mux::resolve_ffmpeg(config) {
        Ok(ffmpeg) => match mux::ffmpeg_version(&ffmpeg).await {
            Ok(version) => {
                println!("[OK]   FFmpeg: {} ({version})", ffmpeg.display());
                Some(ffmpeg)
            }
            Err(e) => {
                println!("[FAIL] FFmpeg: {e}");
                failed = true;
                None
            }
        },
        Err(e) => {
            println!("[FAIL] FFmpeg: {e}");
            failed = true;
            None
        }
    };

    // 5. FFprobe
    let ffprobe_check = match &resolved_ffmpeg {
        Some(ffmpeg) => resolve_ffprobe(ffmpeg),
        None => find_in_path("ffprobe")
            .ok_or_else(|| CrdlError::Mux("ffprobe was not found in PATH".into())),
    };
    match ffprobe_check {
        Ok(ffprobe) => println!("[OK]   FFprobe: {}", ffprobe.display()),
        Err(e) => println!("[WARN] FFprobe: {e}"),
    }

    // 6. mp4decrypt (optional fallback; never fails doctor)
    match find_in_path("mp4decrypt") {
        Some(mp4decrypt) => println!(
            "[OK]   mp4decrypt: {} (optional fallback)",
            mp4decrypt.display()
        ),
        None => println!("[WARN] mp4decrypt: (optional fallback, not installed)"),
    }

    // 7. Output directory
    let out_dir = config.output_dir_path();
    if !out_dir.exists() {
        println!(
            "[WARN] Output directory: {} (does not exist yet)",
            out_dir.display()
        );
    } else if !out_dir.is_dir() {
        println!(
            "[FAIL] Output directory: {} (not a directory)",
            out_dir.display()
        );
        failed = true;
    } else {
        let probe = out_dir.join(format!(
            ".crdl-doctor-probe.{}.{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&probe)
        {
            Ok(_) => {
                let _ = std::fs::remove_file(&probe);
                println!("[OK]   Output directory: {} (writable)", out_dir.display());
            }
            Err(e) => {
                println!(
                    "[FAIL] Output directory: {} is not writable ({e})",
                    out_dir.display()
                );
                failed = true;
            }
        }
    }

    // 8. Archive
    match Archive::new(&out_dir).existing_ids() {
        Ok(ids) => println!("[OK]   Archive: {} recorded episode ID(s)", ids.len()),
        Err(e) => {
            println!("[FAIL] Archive: {e}");
            failed = true;
        }
    }

    if failed {
        return Err(CrdlError::Message(
            "One or more doctor checks failed".into(),
        ));
    }
    Ok(())
}

async fn run_search(config: &Config, args: &SearchArgs) -> Result<()> {
    let client = CrunchyrollClient::from_config(config)?;
    let results = client
        .search(&args.query, &config.request_locale(), args.limit)
        .await?;
    if results.is_empty() {
        println!("No results found for '{}'.", args.query);
        return Ok(());
    }
    for item in results {
        let kind = match item.kind {
            ContentRef::Series(_) => "[series]",
            ContentRef::Episode(_) => "[episode]",
        };
        let mut counts = Vec::new();
        if let Some(s) = item.season_count {
            counts.push(format!("{s} season{}", if s == 1 { "" } else { "s" }));
        }
        if let Some(e) = item.episode_count {
            counts.push(format!("{e} episode{}", if e == 1 { "" } else { "s" }));
        }
        let count_suffix = if counts.is_empty() {
            String::new()
        } else {
            format!(" ({})", counts.join(", "))
        };
        let title = if item.title.trim().is_empty() {
            item.id.as_str()
        } else {
            item.title.trim()
        };
        println!("{kind} {title}{count_suffix}");
        println!("  {}", item.url);
        let compact_desc: String = item
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !compact_desc.is_empty() {
            let snippet: String = compact_desc.chars().take(160).collect();
            let ellipsis = if compact_desc.chars().count() > 160 {
                "..."
            } else {
                ""
            };
            println!("  {snippet}{ellipsis}");
        }
    }
    Ok(())
}

fn redact(value: &str) -> String {
    if value.trim().is_empty() {
        "(not set)".to_string()
    } else {
        "(set)".to_string()
    }
}

fn run_config(config: &Config, path: &Path, args: &ConfigArgs) -> Result<()> {
    match &args.action {
        ConfigAction::Path => println!("{}", path.display()),
        ConfigAction::Show => {
            println!("Configuration file: {}", path.display());
            println!("etp_rt: {}", redact(&config.etp_rt));
            println!(
                "device_id: {}",
                if config.device_id.trim().is_empty() {
                    "(not set)"
                } else {
                    &config.device_id
                }
            );
            println!(
                "wvd: {}",
                config
                    .wvd_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(not set)".into())
            );
            println!(
                "client_id: {}",
                config
                    .client_id_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(not set)".into())
            );
            println!(
                "private_key: {}",
                config
                    .private_key_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(not set)".into())
            );
            println!("api_base_url: {}", config.api_base_url);
            println!("audio_lang: {}", config.audio_lang);
            println!("subs_lang: {}", config.subs_lang);
            println!("cc_lang: {}", config.cc_lang);
            println!(
                "main_language: {}",
                if config.main_language.is_empty() {
                    "(not set)"
                } else {
                    &config.main_language
                }
            );
            println!(
                "main_audio_lang: {}",
                config
                    .effective_main_audio()
                    .unwrap_or_else(|| "(not set)".into())
            );
            println!(
                "main_subs_lang: {}",
                config
                    .effective_main_subs()
                    .unwrap_or_else(|| "(not set)".into())
            );
            println!("track_name_lang: {}", config.track_name_lang.as_str());
            println!(
                "metadata_lang: {}",
                config
                    .metadata_locale()
                    .unwrap_or_else(|| "(automatic)".into())
            );
            println!("video_quality: {}", config.video_quality);
            println!("video_codec: {}", config.video_codec);
            println!("audio_quality: {}", config.audio_quality);
            println!("output_template: {}", config.output_template);
            println!("clean_season_titles: {}", config.clean_season_titles);
            println!("filename_chars: {}", config.filename_chars.as_str());
            println!("different_cuts: {}", config.different_cuts.as_str());
            println!("output_dir: {}", config.output_dir);
            println!("download_delay: {}", config.download_delay);
            println!("cooldown: {}", config.cooldown);
            println!("max_retries: {}", config.max_retries);
            println!("workers: {}", config.workers);
            println!("parallel_episodes: {}", config.parallel_episodes);
            println!("parallel_tracks: {}", config.parallel_tracks);
            println!("resume: {}", config.resume);
            println!("autosave: {}", config.autosave);
            println!("embed_chapters: {}", config.embed_chapters);
            println!("embed_cover: {}", config.embed_cover);
            println!("auto_fonts: {}", config.auto_fonts);
            println!(
                "font_dirs: {}",
                if config.font_dirs.is_empty() {
                    "(default)".to_string()
                } else {
                    config.font_dirs.join(", ")
                }
            );
            println!(
                "ffmpeg: {}",
                if config.ffmpeg.trim().is_empty() {
                    "ffmpeg (PATH)"
                } else {
                    &config.ffmpeg
                }
            );
        }
    }
    Ok(())
}

async fn run_download(
    mut config: Config,
    path: PathBuf,
    args: &DownloadArgs,
    quiet: bool,
    verbose: bool,
    debug_manifest: bool,
) -> Result<()> {
    apply_download_overrides(&mut config, args);

    if args.web {
        let urls = collect_urls(args.url.as_deref(), args.file.as_deref())?;
        let initial_url = urls.into_iter().next();
        return web::run(
            config,
            path,
            WebOptions {
                host: "127.0.0.1".to_string(),
                port: 8787,
                open_browser: false,
                initial_url,
            },
        )
        .await;
    }

    let urls = collect_urls(args.url.as_deref(), args.file.as_deref())?;
    if urls.is_empty() {
        return Err(CrdlError::InvalidInput(
            "No URL given. Use `crdl download <url>`, `--file urls.txt` or `--web`.".into(),
        ));
    }
    let selection = parse_selection(&args.selection);
    selection.validate()?;

    // Metadata only: no FFmpeg, no Widevine device, no playback request.
    if args.dry_run || args.list_tracks {
        for url in &urls {
            if urls.len() > 1 {
                println!("=== {url} ===");
            }
            download::list_tracks(&config, url, &selection).await?;
        }
        return Ok(());
    }

    // Clear upfront errors for missing FFmpeg/device/cookie before network
    // requests are started.
    let ffmpeg = mux::resolve_ffmpeg(&config).map_err(|e| CrdlError::Mux(format!("{e}")))?;
    // Report config/option errors (durations, etc.) early.
    let mut opts = DownloadOptions::from_config(&config, ffmpeg)?;
    opts.overwrite = args.overwrite;
    opts.quiet = quiet;
    opts.verbose = verbose;
    opts.debug_manifest = debug_manifest;
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    opts.cancel = Some(cancel_rx);
    // Main language: args were already written to config/main_*; the derived
    // options already contain them.
    let _ = parse_languages(&config.audio_lang);
    let engine = DownloadEngine::new(&config, opts)?;

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    let _signal_guard = AbortOnDrop(tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!(
                "\nCancelling download and releasing active playback stream (press Ctrl+C again to force quit)..."
            );
            let _ = cancel_tx.send(true);
            if tokio::signal::ctrl_c().await.is_ok() {
                std::process::exit(130);
            }
        }
    }));

    let mut failed = 0usize;
    for (idx, url) in urls.iter().enumerate() {
        if idx > 0 && !quiet {
            println!("--- next URL: {url} ---");
        }
        match engine.download_url(url, &selection).await {
            Ok(()) => {}
            Err(e) if urls.len() == 1 || e.aborts_batch() => return Err(e),
            Err(e) => {
                eprintln!("Error: {url}: {e}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        return Err(CrdlError::Incomplete(format!(
            "{failed} of {} URLs failed",
            urls.len()
        )));
    }
    Ok(())
}

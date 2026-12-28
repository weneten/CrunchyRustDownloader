use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    error::{CrdlError, Result},
    util::{
        expand_tilde, is_all_token, parse_duration, parse_languages, DifferentCuts, FilenameChars,
        TrackNameLang,
    },
};

pub const DEFAULT_API_BASE: &str = "https://www.crunchyroll.com";
pub const DEFAULT_OUTPUT_TEMPLATE: &str =
    "{series}/Season {season:02}/{series} - S{season:02}E{episode:02} - {title}.mkv";
/// Layout expected by Jellyfin, Plex and Kodi (matches the default template).
pub const MEDIA_SERVER_OUTPUT_TEMPLATE: &str = DEFAULT_OUTPUT_TEMPLATE;
/// Shorter layout without repeating the series name in every file name.
pub const SHORT_OUTPUT_TEMPLATE: &str = "{series}/Season {season:02}/{episode:02} - {title}.mkv";

fn default_api_base() -> String {
    DEFAULT_API_BASE.to_string()
}
fn default_audio_lang() -> String {
    "ja-JP".to_string()
}
fn default_subs_lang() -> String {
    "de-DE".to_string()
}
fn default_video_quality() -> String {
    "1080p".to_string()
}
fn default_video_codec() -> String {
    "auto".to_string()
}
fn default_audio_quality() -> String {
    "192k".to_string()
}
fn default_output_template() -> String {
    DEFAULT_OUTPUT_TEMPLATE.to_string()
}
fn default_output_dir() -> String {
    ".".to_string()
}
fn default_download_delay() -> String {
    "0s".to_string()
}
fn default_cooldown() -> String {
    "60s".to_string()
}
fn default_max_retries() -> u32 {
    5
}
fn default_workers() -> usize {
    10
}
fn default_parallel_episodes() -> usize {
    1
}

fn default_parallel_tracks() -> usize {
    3
}
fn default_clean_season_titles() -> bool {
    true
}
fn default_segment_retry_base_ms() -> u64 {
    500
}
fn default_resume() -> bool {
    true
}
fn default_autosave() -> bool {
    true
}
fn default_embed_chapters() -> bool {
    true
}

/// Settings persisted in `~/.config/crdl-rs/config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// `etp_rt` cookie of your own Crunchyroll account.
    pub etp_rt: String,
    /// Persistent device UUID sent to Crunchyroll's auth endpoint.
    #[serde(default)]
    pub device_id: String,
    /// Path to a `.wvd` file (v1/v2).
    pub wvd: String,
    /// Alternative: `client_id.bin` + `private_key.pem`.
    pub client_id: String,
    pub private_key: String,
    /// Base URL of the Crunchyroll web API (overridable for tests/proxies).
    #[serde(default = "default_api_base")]
    pub api_base_url: String,

    #[serde(default = "default_audio_lang")]
    pub audio_lang: String,
    #[serde(default = "default_subs_lang")]
    pub subs_lang: String,
    #[serde(default)]
    pub cc_lang: String,
    #[serde(default)]
    pub main_language: String,
    #[serde(default)]
    pub main_audio_lang: String,
    #[serde(default)]
    pub main_subs_lang: String,
    /// Language of the audio/subtitle track names in the MKV: `"english"`,
    /// `"german"` or `"native"`.
    #[serde(default)]
    pub track_name_lang: TrackNameLang,
    /// Locale of series, season and episode titles, e.g. `"en-US"`; empty = automatic.
    #[serde(default)]
    pub metadata_lang: String,

    #[serde(default = "default_video_quality")]
    pub video_quality: String,
    /// Preferred video codec: `"auto"`, `"avc"`, `"h264"`, `"hevc"`, `"h265"`, `"av1"`.
    #[serde(default = "default_video_codec")]
    pub video_codec: String,
    #[serde(default = "default_audio_quality")]
    pub audio_quality: String,
    #[serde(default = "default_output_template")]
    pub output_template: String,
    /// Remove suffixes like `(Korean Version)` or `(1156-current)` from `{season_title}`.
    #[serde(default = "default_clean_season_titles")]
    pub clean_season_titles: bool,
    /// Characters replaced in file names: `"native"` (only what this system
    /// forbids) or `"windows"` (also safe for Windows, FAT and exFAT).
    #[serde(default)]
    pub filename_chars: FilenameChars,
    /// Dubs of a differently cut version: `"separate"` (own file with its own
    /// picture) or `"skip"`.
    #[serde(default)]
    pub different_cuts: DifferentCuts,
    #[serde(default = "default_output_dir")]
    pub output_dir: String,

    /// Minimum delay between episodes, e.g. `"30s"`.
    #[serde(default = "default_download_delay")]
    pub download_delay: String,
    /// Base cooldown for `TOO_MANY_ACTIVE_STREAMS`/HTTP 429, e.g. `"60s"`.
    #[serde(default = "default_cooldown")]
    pub cooldown: String,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_workers")]
    pub workers: usize,
    /// Video/audio tracks of an episode that are downloaded at the same time.
    /// Episodes the Web UI queue downloads at the same time (1-4). Playback
    /// sessions are still opened one after another.
    #[serde(default = "default_parallel_episodes")]
    pub parallel_episodes: usize,
    #[serde(default = "default_parallel_tracks")]
    pub parallel_tracks: usize,
    #[serde(default = "default_segment_retry_base_ms")]
    pub segment_retry_base_ms: u64,
    #[serde(default = "default_resume")]
    pub resume: bool,
    /// Automatically save UI settings after every change.
    #[serde(default = "default_autosave")]
    pub autosave: bool,
    /// Embed intro/ending/recap/preview skip-event chapters into the MKV.
    #[serde(default = "default_embed_chapters")]
    pub embed_chapters: bool,
    /// Embed episode thumbnail as cover art in the MKV.
    #[serde(default)]
    pub embed_cover: bool,
    /// Automatically attach fonts referenced by ASS subtitles.
    #[serde(default)]
    pub auto_fonts: bool,
    /// Additional directories to search for fonts when `auto_fonts` is enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub font_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// Optional path to FFmpeg; empty = `ffmpeg` from `PATH`.
    #[serde(default)]
    pub ffmpeg: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            etp_rt: String::new(),
            device_id: String::new(),
            wvd: String::new(),
            client_id: String::new(),
            private_key: String::new(),
            api_base_url: default_api_base(),
            audio_lang: default_audio_lang(),
            subs_lang: default_subs_lang(),
            cc_lang: String::new(),
            main_language: String::new(),
            main_audio_lang: String::new(),
            main_subs_lang: String::new(),
            track_name_lang: TrackNameLang::default(),
            metadata_lang: String::new(),
            video_quality: default_video_quality(),
            video_codec: default_video_codec(),
            audio_quality: default_audio_quality(),
            output_template: default_output_template(),
            clean_season_titles: default_clean_season_titles(),
            filename_chars: FilenameChars::default(),
            different_cuts: DifferentCuts::default(),
            output_dir: default_output_dir(),
            download_delay: default_download_delay(),
            cooldown: default_cooldown(),
            max_retries: default_max_retries(),
            workers: default_workers(),
            parallel_episodes: default_parallel_episodes(),
            parallel_tracks: default_parallel_tracks(),
            segment_retry_base_ms: default_segment_retry_base_ms(),
            resume: default_resume(),
            autosave: default_autosave(),
            embed_chapters: default_embed_chapters(),
            embed_cover: false,
            auto_fonts: false,
            font_dirs: Vec::new(),
            attachments: Vec::new(),
            ffmpeg: String::new(),
        }
    }
}

/// Default path of the configuration file. `CRDL_CONFIG` takes precedence, then
/// `XDG_CONFIG_HOME`, else `%APPDATA%\crdl-rs\config.toml` or
/// `%USERPROFILE%\.config\crdl-rs\config.toml` on Windows, or
/// `$HOME/.config/crdl-rs/config.toml` on Unix.
pub fn default_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("CRDL_CONFIG") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("crdl-rs").join("config.toml");
        }
    }
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            if !appdata.is_empty() {
                return PathBuf::from(appdata).join("crdl-rs").join("config.toml");
            }
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            if !profile.is_empty() {
                return PathBuf::from(profile)
                    .join(".config")
                    .join("crdl-rs")
                    .join("config.toml");
            }
        }
    } else if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join("crdl-rs")
                .join("config.toml");
        }
    }
    PathBuf::from(".config").join("crdl-rs").join("config.toml")
}

impl Config {
    /// Loads the configuration; a missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let mut cfg: Config = toml::from_str(&text).map_err(|e| {
                    CrdlError::Config(format!("Could not read {}: {e}", path.display()))
                })?;
                cfg.normalize();
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(CrdlError::Config(format!(
                "Could not read {}: {e}",
                path.display()
            ))),
        }
    }

    /// Saves the configuration atomically and with restrictive permissions (0600)
    /// because it contains the `etp_rt` cookie.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    CrdlError::Config(format!(
                        "Could not create configuration directory {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| CrdlError::Config(format!("Could not serialize configuration: {e}")))?;
        let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
        {
            let mut opts = fs::OpenOptions::new();
            opts.create(true).truncate(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp).map_err(|e| {
                CrdlError::Config(format!(
                    "Could not create temporary configuration file {}: {e}",
                    tmp.display()
                ))
            })?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            CrdlError::Config(format!(
                "Could not save configuration {}: {e}",
                path.display()
            ))
        })?;
        Ok(())
    }

    /// Applies environment variables (only if set).
    pub fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("CRUNCHYROLL_ETP_RT") {
            if !v.trim().is_empty() {
                self.etp_rt = v.trim().to_string();
            }
        }
        if let Ok(v) = std::env::var("CRDL_WVD") {
            if !v.trim().is_empty() {
                self.wvd = v;
            }
        }
        if let Ok(v) = std::env::var("CRDL_API_BASE_URL") {
            if !v.trim().is_empty() {
                self.api_base_url = v;
            }
        }
        if let Ok(v) = std::env::var("CRDL_FFMPEG") {
            if !v.trim().is_empty() {
                self.ffmpeg = v;
            }
        }
    }

    fn normalize(&mut self) {
        if self.api_base_url.trim().is_empty() {
            self.api_base_url = DEFAULT_API_BASE.to_string();
        }
        if self.output_template.trim().is_empty() {
            self.output_template = DEFAULT_OUTPUT_TEMPLATE.to_string();
        }
        if self.output_dir.trim().is_empty() {
            self.output_dir = ".".to_string();
        }
        self.device_id = self.device_id.trim().to_string();
        self.video_codec = self.video_codec.trim().to_ascii_lowercase();
        if self.video_codec.is_empty() {
            self.video_codec = default_video_codec();
        }
        self.audio_lang = self.audio_lang.trim().to_string();
        self.subs_lang = self.subs_lang.trim().to_string();
        self.cc_lang = self.cc_lang.trim().to_string();
        self.main_language = self.main_language.trim().to_string();
        self.main_audio_lang = self.main_audio_lang.trim().to_string();
        self.main_subs_lang = self.main_subs_lang.trim().to_string();
    }

    /// Ensures `device_id` is populated, generating and storing a UUID v4 if empty.
    pub fn ensure_device_id(&mut self) -> String {
        let trimmed = self.device_id.trim();
        if trimmed.is_empty() {
            self.device_id = Uuid::new_v4().to_string();
        } else if trimmed.len() != self.device_id.len() {
            self.device_id = trimmed.to_string();
        }
        self.device_id.clone()
    }

    pub fn download_delay(&self) -> Result<Duration> {
        parse_duration(&self.download_delay)
    }

    pub fn cooldown(&self) -> Result<Duration> {
        parse_duration(&self.cooldown)
    }

    pub fn segment_retry_base(&self) -> Duration {
        Duration::from_millis(self.segment_retry_base_ms)
    }

    pub fn wvd_path(&self) -> Option<PathBuf> {
        let trimmed = self.wvd.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(expand_tilde(trimmed))
        }
    }

    pub fn client_id_path(&self) -> Option<PathBuf> {
        let trimmed = self.client_id.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(expand_tilde(trimmed))
        }
    }

    pub fn private_key_path(&self) -> Option<PathBuf> {
        let trimmed = self.private_key.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(expand_tilde(trimmed))
        }
    }

    /// Output template with the presets `default`, `jellyfin`, `plex` and `short` resolved.
    pub fn resolved_output_template(&self) -> &str {
        match self.output_template.trim().to_ascii_lowercase().as_str() {
            "default" => DEFAULT_OUTPUT_TEMPLATE,
            "jellyfin" | "plex" => MEDIA_SERVER_OUTPUT_TEMPLATE,
            "short" => SHORT_OUTPUT_TEMPLATE,
            _ => &self.output_template,
        }
    }

    pub fn output_dir_path(&self) -> PathBuf {
        expand_tilde(self.output_dir.trim())
    }

    pub fn attachment_paths(&self) -> Vec<PathBuf> {
        self.attachments
            .iter()
            .filter(|s| !s.trim().is_empty())
            .map(|s| expand_tilde(s.trim()))
            .collect()
    }

    pub fn font_dir_paths(&self) -> Vec<PathBuf> {
        self.font_dirs
            .iter()
            .filter(|s| !s.trim().is_empty())
            .map(|s| expand_tilde(s.trim()))
            .collect()
    }

    /// Effective main languages: `main_language` overrides the
    /// language-specific values (`--main-lang` takes precedence over
    /// `--main-audio-lang`/`--main-subs-lang`).
    pub fn effective_main_audio(&self) -> Option<String> {
        non_empty(&self.main_language).or_else(|| non_empty(&self.main_audio_lang))
    }

    /// Explicit metadata locale; `english`/`en` and `german`/`de` are accepted
    /// as shorthands.
    pub fn metadata_locale(&self) -> Option<String> {
        let value = non_empty(&self.metadata_lang)?;
        Some(match value.to_ascii_lowercase().as_str() {
            "en" | "english" => "en-US".to_string(),
            "de" | "german" => "de-DE".to_string(),
            _ => value,
        })
    }

    /// Locale in which titles are requested from the API.
    pub fn request_locale(&self) -> String {
        self.metadata_locale()
            .or_else(|| first_explicit(&self.subs_lang))
            .or_else(|| self.effective_main_subs())
            .unwrap_or_else(|| "en-US".to_string())
    }

    /// Audio language preferred in metadata requests.
    pub fn request_audio_locale(&self) -> String {
        first_explicit(&self.audio_lang)
            .or_else(|| self.effective_main_audio())
            .unwrap_or_else(|| "ja-JP".to_string())
    }

    pub fn effective_main_subs(&self) -> Option<String> {
        non_empty(&self.main_language).or_else(|| non_empty(&self.main_subs_lang))
    }
}

fn first_explicit(langs: &str) -> Option<String> {
    parse_languages(langs)
        .into_iter()
        .find(|l| !is_all_token(l))
}

pub fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_requirements() {
        let cfg = Config::default();
        assert_eq!(cfg.audio_lang, "ja-JP");
        assert_eq!(cfg.subs_lang, "de-DE");
        assert_eq!(cfg.video_quality, "1080p");
        assert_eq!(cfg.audio_quality, "192k");
        assert_eq!(
            cfg.output_template,
            "{series}/Season {season:02}/{series} - S{season:02}E{episode:02} - {title}.mkv"
        );
        assert_eq!(cfg.download_delay().unwrap(), Duration::ZERO);
        assert_eq!(cfg.cooldown().unwrap(), Duration::from_secs(60));
        assert_eq!(cfg.workers, 10);
        assert!(cfg.resume);
        assert!(cfg.autosave);
        assert!(cfg.device_id.is_empty());
        assert_eq!(cfg.video_codec, "auto");
        assert!(cfg.embed_chapters);
        assert!(!cfg.embed_cover);
        assert!(!cfg.auto_fonts);
        assert!(cfg.font_dirs.is_empty());
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "etp_rt = \"abc\"\nmain_language = \"de-DE\"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.etp_rt, "abc");
        assert_eq!(cfg.main_language, "de-DE");
        assert_eq!(cfg.audio_lang, "ja-JP");
        assert_eq!(cfg.effective_main_audio().as_deref(), Some("de-DE"));
        assert_eq!(cfg.effective_main_subs().as_deref(), Some("de-DE"));
        assert!(cfg.autosave);
        assert_eq!(cfg.video_codec, "auto");
        assert!(cfg.embed_chapters);
        assert!(!cfg.embed_cover);
        assert!(!cfg.auto_fonts);
        assert!(cfg.device_id.is_empty());
        assert!(cfg.font_dirs.is_empty());
    }

    #[test]
    fn new_fields_roundtrip_and_normalize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "device_id = \"  dev-123  \"\nvideo_codec = \"  HEVC  \"\nembed_chapters = false\nembed_cover = true\nauto_fonts = true\nfont_dirs = [\"~/fonts\", \"/usr/share/fonts\"]\n",
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.device_id, "dev-123");
        assert_eq!(loaded.video_codec, "hevc");
        assert!(!loaded.embed_chapters);
        assert!(loaded.embed_cover);
        assert!(loaded.auto_fonts);
        assert_eq!(loaded.font_dirs, vec!["~/fonts", "/usr/share/fonts"]);
        let paths = loaded.font_dir_paths();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[1], PathBuf::from("/usr/share/fonts"));

        // Empty video_codec normalizes to "auto".
        fs::write(&path, "video_codec = \"   \"\n").unwrap();
        let normalized = Config::load(&path).unwrap();
        assert_eq!(normalized.video_codec, "auto");

        // Full save/load roundtrip preserves new fields.
        loaded.save(&path).unwrap();
        let roundtripped = Config::load(&path).unwrap();
        assert_eq!(roundtripped, loaded);
    }

    #[test]
    fn ensure_device_id_generates_once_and_preserves_existing() {
        let mut cfg = Config::default();
        assert!(cfg.device_id.is_empty());
        let first = cfg.ensure_device_id();
        assert!(!first.is_empty());
        assert!(Uuid::parse_str(&first).is_ok());
        assert_eq!(cfg.device_id, first);
        // Subsequent calls keep the exact same ID.
        assert_eq!(cfg.ensure_device_id(), first);

        // Existing whitespace-padded device_id is trimmed and kept.
        let mut custom = Config {
            device_id: "  my-device-id  ".into(),
            ..Config::default()
        };
        assert_eq!(custom.ensure_device_id(), "my-device-id");
        assert_eq!(custom.device_id, "my-device-id");
    }

    #[test]
    fn autosave_false_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = Config {
            autosave: false,
            ..Config::default()
        };
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert!(!loaded.autosave);
    }

    #[test]
    fn track_name_lang_parses_and_rejects_unknown_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "").unwrap();
        let load = || Config::load(&path).map(|c| c.track_name_lang);
        assert_eq!(load().unwrap(), TrackNameLang::English);
        for (value, expected) in [
            ("german", TrackNameLang::German),
            ("de", TrackNameLang::German),
            ("native", TrackNameLang::Native),
        ] {
            fs::write(&path, format!("track_name_lang = \"{value}\"\n")).unwrap();
            assert_eq!(load().unwrap(), expected);
        }
        fs::write(&path, "track_name_lang = \"klingon\"\n").unwrap();
        assert!(load().is_err());
    }

    #[test]
    fn metadata_locale_resolves_shorthands() {
        let locale = |value: &str| {
            Config {
                metadata_lang: value.into(),
                ..Config::default()
            }
            .metadata_locale()
        };
        assert_eq!(locale(""), None);
        assert_eq!(locale("English").as_deref(), Some("en-US"));
        assert_eq!(locale("de").as_deref(), Some("de-DE"));
        assert_eq!(locale("fr-FR").as_deref(), Some("fr-FR"));
    }

    #[test]
    fn save_roundtrip_uses_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let cfg = Config {
            etp_rt: "secret-cookie".into(),
            wvd: "/tmp/device.wvd".into(),
            ..Config::default()
        };
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, cfg);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}

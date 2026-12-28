use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, SystemTime},
};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::error::{CrdlError, Result};

/// Parses durations such as `30s`, `500ms`, `2m`, `1h` or a bare number as
/// seconds. Used for CLI flags and configuration values.
pub fn parse_duration(input: &str) -> Result<Duration> {
    let text = input.trim();
    if text.is_empty() {
        return Err(CrdlError::InvalidInput("empty duration".into()));
    }
    let (number, unit) = match text.find(|c: char| c.is_ascii_alphabetic()) {
        Some(idx) => (&text[..idx], text[idx..].trim().to_ascii_lowercase()),
        None => (text, "s".to_string()),
    };
    let value: f64 = number
        .trim()
        .parse()
        .map_err(|_| CrdlError::InvalidInput(format!("invalid duration: {input}")))?;
    if value.is_nan() || value.is_infinite() || value < 0.0 {
        return Err(CrdlError::InvalidInput(format!(
            "invalid duration: {input}"
        )));
    }
    let seconds = match unit.as_str() {
        "ms" => value / 1000.0,
        "s" | "sec" | "secs" | "second" | "seconds" | "sek" | "sekunden" => value,
        "m" | "min" | "mins" | "minute" | "minutes" | "minuten" => value * 60.0,
        "h" | "hr" | "hrs" | "hour" | "hours" | "stunde" | "stunden" => value * 3600.0,
        _ => {
            return Err(CrdlError::InvalidInput(format!(
                "invalid time unit in {input} (allowed: ms, s, m, h)"
            )))
        }
    };
    Ok(Duration::from_secs_f64(seconds))
}

/// Formats a duration compactly for logs and countdowns.
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if duration.subsec_millis() > 0 && secs == 0 {
        return format!("{}ms", duration.as_millis());
    }
    if secs >= 3600 {
        format!(
            "{}h{:02}m{:02}s",
            secs / 3600,
            (secs % 3600) / 60,
            secs % 60
        )
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}s", secs)
    }
}

/// Splits comma-separated language lists. Empty entries are discarded.
pub fn parse_languages(input: &str) -> Vec<String> {
    input
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub fn is_all_token(value: &str) -> bool {
    value.eq_ignore_ascii_case("all")
}

pub fn contains_all(langs: &[String]) -> bool {
    langs.iter().any(|l| is_all_token(l))
}

pub fn preferred_request_locale(langs: &[String], fallback: &str) -> String {
    langs
        .iter()
        .find(|l| !is_all_token(l))
        .cloned()
        .unwrap_or_else(|| fallback.to_string())
}

pub fn same_locale(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Finds a language in a list ignoring case and returns the canonical
/// spelling from `available`.
pub fn canonical_locale(available: &[String], wanted: &str) -> Option<String> {
    available.iter().find(|l| same_locale(l, wanted)).cloned()
}

/// Which characters are replaced in file names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum FilenameChars {
    /// Only what the current system forbids; on Linux `/` and control characters.
    #[default]
    Native,
    /// Everything that causes problems on Windows, FAT or exFAT.
    Windows,
}

impl FilenameChars {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Windows => "windows",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Native => Self::Windows,
            Self::Windows => Self::Native,
        }
    }
}

/// What happens to dubs whose version of the episode is cut differently, so that
/// their sound does not fit the picture of the main audio language.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum DifferentCuts {
    /// A second file next to the first one, with the picture of that version.
    #[default]
    Separate,
    /// Not downloaded, with a warning.
    Skip,
}

impl DifferentCuts {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Separate => "separate",
            Self::Skip => "skip",
        }
    }
}

/// Sanitizes a single path component for file systems on Linux, Windows and
/// macOS.
pub fn sanitize_component(input: &str) -> String {
    sanitize_file_name(input, FilenameChars::Windows)
}

/// Sanitizes a series, season or episode title for use as a path component.
pub fn sanitize_file_name(input: &str, chars: FilenameChars) -> String {
    let strict = chars == FilenameChars::Windows || cfg!(windows);
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let mapped = match ch {
            '/' => '_',
            ':' if strict || cfg!(target_os = "macos") => '_',
            '\\' | '*' | '?' | '"' | '<' | '>' | '|' if strict => '_',
            c if c.is_control() => '_',
            c => c,
        };
        out.push(mapped);
    }
    let trimmed = if strict {
        out.trim().trim_end_matches(['.', ' ']).trim()
    } else {
        out.trim()
    };
    // "." and ".." would refer to directories.
    let mut result = if matches!(trimmed, "" | "." | "..") {
        "Untitled".to_string()
    } else {
        trimmed.to_string()
    };
    // Do not let file names grow without bound (truncate UTF-8 safely).
    if result.chars().count() > 160 {
        result = result
            .chars()
            .take(160)
            .collect::<String>()
            .trim()
            .to_string();
        if result.is_empty() {
            result = "Untitled".to_string();
        }
    }
    result
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn expand_tilde_with(input: &str, home: Option<&Path>, windows: bool) -> PathBuf {
    if input == "~" {
        if let Some(home) = home {
            return home.to_path_buf();
        }
    } else if let Some(rest) = input
        .strip_prefix("~/")
        .or_else(|| windows.then(|| input.strip_prefix("~\\")).flatten())
    {
        if let Some(home) = home {
            return home.join(rest);
        }
    }
    PathBuf::from(input)
}

/// Replaces `~` at the start of the path with `$HOME` (or `%USERPROFILE%` on Windows).
pub fn expand_tilde(input: &str) -> PathBuf {
    let home = home_dir();
    expand_tilde_with(input, home.as_deref(), cfg!(windows))
}

fn windows_path_extensions(pathext: Option<&std::ffi::OsStr>) -> Vec<String> {
    let mut exts: Vec<String> = Vec::new();
    let mut push_unique = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let normalized = if trimmed.starts_with('.') {
            trimmed.to_ascii_lowercase()
        } else {
            format!(".{}", trimmed.to_ascii_lowercase())
        };
        if !exts.contains(&normalized) {
            exts.push(normalized);
        }
    };

    if let Some(raw) = pathext {
        for part in raw.to_string_lossy().split(';') {
            push_unique(part);
        }
    }
    for default_ext in [".exe", ".cmd", ".bat"] {
        push_unique(default_ext);
    }
    exts
}

fn find_in_path_env(
    program: &str,
    path: &std::ffi::OsStr,
    pathext: Option<&std::ffi::OsStr>,
    windows: bool,
) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let try_exts = windows && Path::new(program).extension().is_none();
    let exts = if try_exts {
        windows_path_extensions(pathext)
    } else {
        Vec::new()
    };

    for dir in std::env::split_paths(path) {
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        if try_exts {
            for ext in &exts {
                let candidate = dir.join(format!("{program}{ext}"));
                if is_executable(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Searches for an executable program in `PATH`.
pub fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let pathext = std::env::var_os("PATHEXT");
    find_in_path_env(program, &path, pathext.as_deref(), cfg!(windows))
}

/// Opens `url` in the system's default web browser without waiting for the
/// browser process to exit.
pub fn open_browser(url: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };

    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };

    #[cfg(all(not(target_os = "macos"), not(windows)))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Episode number with up to two decimals, e.g. `7` or `7.5` for a recap.
/// Stored in hundredths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct EpisodeNumber(u32);

impl EpisodeNumber {
    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    fn whole(self) -> u32 {
        self.0 / 100
    }

    /// The whole number, or `None` for fractional numbers and zero.
    pub fn regular(self) -> Option<u32> {
        (self.0 > 0 && self.0 % 100 == 0).then(|| self.whole())
    }

    /// Lowers the number by `offset` episodes unless that would leave nothing.
    pub fn shifted_down(self, offset: u32) -> Self {
        match self.0.checked_sub(offset.saturating_mul(100)) {
            Some(n) if n > 0 => Self(n),
            _ => self,
        }
    }

    fn fraction(self) -> String {
        match self.0 % 100 {
            0 => String::new(),
            f if f % 10 == 0 => format!(".{}", f / 10),
            f => format!(".{f:02}"),
        }
    }
}

impl From<i32> for EpisodeNumber {
    fn from(value: i32) -> Self {
        Self(u32::try_from(value).unwrap_or(0).saturating_mul(100))
    }
}

impl FromStr for EpisodeNumber {
    type Err = CrdlError;

    fn from_str(input: &str) -> Result<Self> {
        let text = input.trim();
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
        let number = (digits(whole) && digits(fraction) && fraction.len() <= 2)
            .then(|| {
                let fraction: u32 = format!("{fraction:0<2}").parse().ok()?;
                whole
                    .parse::<u32>()
                    .ok()?
                    .checked_mul(100)?
                    .checked_add(fraction)
            })
            .flatten();
        number
            .map(Self)
            .ok_or_else(|| CrdlError::InvalidInput(format!("invalid episode number: {input}")))
    }
}

/// A width such as `{:02}` applies to the whole part: `07`, `07.5`.
impl fmt::Display for EpisodeNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let width = f.width().unwrap_or(0);
        write!(f, "{:0width$}{}", self.whole(), self.fraction())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SeasonRange {
    Single(i32),
    Range(i32, i32),
}

/// Comma-separated season selection supporting single numbers and inclusive
/// ranges, e.g. `"1"`, `"1,3"`, `"1-3"`, `"1,3-5"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonSpec {
    parts: Vec<SeasonRange>,
}

impl SeasonSpec {
    pub fn single(n: i32) -> Self {
        Self {
            parts: vec![SeasonRange::Single(n)],
        }
    }

    pub fn matches(&self, season: i32) -> bool {
        self.parts.iter().any(|part| match *part {
            SeasonRange::Single(n) => season == n,
            SeasonRange::Range(start, end) => season >= start && season <= end,
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.parts.is_empty() {
            return Err(CrdlError::InvalidInput("empty season selection".into()));
        }
        for part in &self.parts {
            match *part {
                SeasonRange::Single(n) => {
                    if n < 1 {
                        return Err(CrdlError::InvalidInput(format!(
                            "season number must be >= 1, got {n}"
                        )));
                    }
                }
                SeasonRange::Range(start, end) => {
                    if start < 1 || end < 1 {
                        return Err(CrdlError::InvalidInput(format!(
                            "season numbers must be >= 1, got {start}-{end}"
                        )));
                    }
                    if start > end {
                        return Err(CrdlError::InvalidInput(format!(
                            "season range start ({start}) must be <= end ({end})"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn is_single(&self) -> Option<i32> {
        if self.parts.len() != 1 {
            return None;
        }
        match self.parts[0] {
            SeasonRange::Single(n) => Some(n),
            SeasonRange::Range(start, end) if start == end => Some(start),
            SeasonRange::Range(_, _) => None,
        }
    }
}

impl FromStr for SeasonSpec {
    type Err = CrdlError;

    fn from_str(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(CrdlError::InvalidInput("empty season selection".into()));
        }
        let mut parts = Vec::new();
        for token in trimmed.split(',') {
            let token = token.trim();
            if token.is_empty() {
                return Err(CrdlError::InvalidInput(format!(
                    "invalid season selection: {input}"
                )));
            }
            if let Some((left, right)) = token.split_once('-') {
                let start: i32 = left.trim().parse().map_err(|_| {
                    CrdlError::InvalidInput(format!("invalid season selection: {input}"))
                })?;
                let end: i32 = right.trim().parse().map_err(|_| {
                    CrdlError::InvalidInput(format!("invalid season selection: {input}"))
                })?;
                parts.push(SeasonRange::Range(start, end));
            } else {
                let value: i32 = token.parse().map_err(|_| {
                    CrdlError::InvalidInput(format!("invalid season selection: {input}"))
                })?;
                parts.push(SeasonRange::Single(value));
            }
        }
        let spec = Self { parts };
        spec.validate()?;
        Ok(spec)
    }
}

impl fmt::Display for SeasonSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, part) in self.parts.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            match *part {
                SeasonRange::Single(n) => write!(f, "{n}")?,
                SeasonRange::Range(start, end) => write!(f, "{start}-{end}")?,
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EpisodeRange {
    Single(EpisodeNumber),
    Range(EpisodeNumber, EpisodeNumber),
}

/// Comma-separated episode selection supporting single numbers (including
/// decimals like `7.5`) and inclusive ranges, e.g. `"5"`, `"1-12"`,
/// `"1-3,7.5,10-12"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeSpec {
    parts: Vec<EpisodeRange>,
}

impl EpisodeSpec {
    pub fn single(n: EpisodeNumber) -> Self {
        Self {
            parts: vec![EpisodeRange::Single(n)],
        }
    }

    pub fn matches(&self, ep: EpisodeNumber) -> bool {
        self.parts.iter().any(|part| match *part {
            EpisodeRange::Single(n) => ep == n,
            EpisodeRange::Range(start, end) => ep >= start && ep <= end,
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.parts.is_empty() {
            return Err(CrdlError::InvalidInput("empty episode selection".into()));
        }
        for part in &self.parts {
            match *part {
                EpisodeRange::Single(n) => {
                    if n.is_zero() {
                        return Err(CrdlError::InvalidInput("episode number must be > 0".into()));
                    }
                }
                EpisodeRange::Range(start, end) => {
                    if start.is_zero() || end.is_zero() {
                        return Err(CrdlError::InvalidInput(format!(
                            "episode numbers must be > 0, got {start}-{end}"
                        )));
                    }
                    if start > end {
                        return Err(CrdlError::InvalidInput(format!(
                            "episode range start ({start}) must be <= end ({end})"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn is_single(&self) -> Option<EpisodeNumber> {
        if self.parts.len() != 1 {
            return None;
        }
        match self.parts[0] {
            EpisodeRange::Single(n) => Some(n),
            EpisodeRange::Range(start, end) if start == end => Some(start),
            EpisodeRange::Range(_, _) => None,
        }
    }
}

impl FromStr for EpisodeSpec {
    type Err = CrdlError;

    fn from_str(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(CrdlError::InvalidInput("empty episode selection".into()));
        }
        let mut parts = Vec::new();
        for token in trimmed.split(',') {
            let token = token.trim();
            if token.is_empty() {
                return Err(CrdlError::InvalidInput(format!(
                    "invalid episode selection: {input}"
                )));
            }
            if let Some((left, right)) = token.split_once('-') {
                let start: EpisodeNumber = left.trim().parse().map_err(|_| {
                    CrdlError::InvalidInput(format!("invalid episode selection: {input}"))
                })?;
                let end: EpisodeNumber = right.trim().parse().map_err(|_| {
                    CrdlError::InvalidInput(format!("invalid episode selection: {input}"))
                })?;
                parts.push(EpisodeRange::Range(start, end));
            } else {
                let value: EpisodeNumber = token.parse().map_err(|_| {
                    CrdlError::InvalidInput(format!("invalid episode selection: {input}"))
                })?;
                parts.push(EpisodeRange::Single(value));
            }
        }
        let spec = Self { parts };
        spec.validate()?;
        Ok(spec)
    }
}

impl fmt::Display for EpisodeSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, part) in self.parts.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            match *part {
                EpisodeRange::Single(n) => write!(f, "{n}")?,
                EpisodeRange::Range(start, end) => write!(f, "{start}-{end}")?,
            }
        }
        Ok(())
    }
}

/// Formats a transfer rate in bytes per second (e.g. `"12.4 MB/s"`, `"840 KB/s"`, `"512 B/s"`).
pub fn format_bytes_speed(bytes_per_sec: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    if bytes_per_sec >= GB {
        format!("{:.2} GB/s", bytes_per_sec / GB)
    } else if bytes_per_sec >= MB {
        format!("{:.1} MB/s", bytes_per_sec / MB)
    } else if bytes_per_sec >= KB {
        format!("{:.0} KB/s", bytes_per_sec / KB)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}

/// Formats a byte count cleanly (e.g. `"142.3 MB"`, `"1.24 GB"`, `"512 KB"`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Removes trailing qualifiers that are not part of the actual season name:
/// `(Korean Version)`, `(English Dub)` and episode ranges like `(1156-current)`.
pub fn clean_season_title(title: &str) -> &str {
    let mut title = title.trim();
    while let Some((rest, inner)) = title.strip_suffix(')').and_then(|t| t.rsplit_once('(')) {
        let inner = inner.trim().to_ascii_lowercase();
        let is_range = inner.split_once(['-', '–']).is_some_and(|(from, to)| {
            let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            number(from.trim()) && (number(to.trim()) || to.trim() == "current")
        });
        let is_variant = inner.ends_with("version") || inner.ends_with(" dub");
        if rest.trim().is_empty() || !(is_range || is_variant) {
            break;
        }
        title = rest.trim_end();
    }
    title
}

#[derive(Debug, Clone)]
pub struct OutputMeta<'a> {
    pub series: &'a str,
    pub season: i32,
    pub season_title: &'a str,
    pub episode: EpisodeNumber,
    pub title: &'a str,
    pub series_id: &'a str,
    pub season_id: &'a str,
    pub episode_id: &'a str,
    pub quality: &'a str,
    pub filename_chars: FilenameChars,
}

/// Renders the output template. Supported placeholders:
/// `{series}`, `{season}`, `{season:02}`, `{episode}`, `{episode:02}`,
/// `{season_title}`, `{title}`, `{episode_title}`, `{series_id}`, `{season_id}`, `{episode_id}`,
/// `{quality}`. Values are sanitized, slashes in the template are kept.
pub fn render_output_template(template: &str, meta: &OutputMeta<'_>) -> Result<String> {
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch != '{' {
            if ch == '}' {
                return Err(CrdlError::InvalidInput(format!(
                    "invalid output template (closing brace without opening one): {template}"
                )));
            }
            out.push(ch);
            continue;
        }
        let Some(end_rel) = template[idx + ch.len_utf8()..].find('}') else {
            return Err(CrdlError::InvalidInput(format!(
                "invalid output template (missing closing brace): {template}"
            )));
        };
        let end = idx + ch.len_utf8() + end_rel;
        let inner = &template[idx + ch.len_utf8()..end];
        // Advance the iterator past the closing brace.
        while let Some(&(next_idx, _)) = chars.peek() {
            if next_idx <= end {
                chars.next();
            } else {
                break;
            }
        }
        let (name, spec) = match inner.split_once(':') {
            Some((n, s)) => (n.trim(), Some(s.trim())),
            None => (inner.trim(), None),
        };
        let raw = match name {
            "series" => meta.series.to_string(),
            "season" | "season_number" => meta.season.to_string(),
            "season_title" => {
                let title = meta.season_title.trim();
                if title.is_empty() {
                    format!("Season {}", meta.season)
                } else {
                    title.to_string()
                }
            }
            "episode" | "episode_number" => meta.episode.to_string(),
            "episode_title" | "title" => meta.title.to_string(),
            "series_id" => meta.series_id.to_string(),
            "season_id" => meta.season_id.to_string(),
            "episode_id" => meta.episode_id.to_string(),
            "quality" => meta.quality.to_string(),
            other => {
                return Err(CrdlError::InvalidInput(format!(
                    "unknown placeholder {{{other}}} in output template"
                )))
            }
        };
        let value = match name {
            "season" | "season_number" => match spec {
                None => raw,
                Some(spec) => format_number(meta.season.into(), spec)?,
            },
            "episode" | "episode_number" => match spec {
                None => raw,
                Some(spec) => format!(
                    "{}{}",
                    format_number(meta.episode.whole().into(), spec)?,
                    meta.episode.fraction()
                ),
            },
            _ => {
                if spec.is_some() {
                    return Err(CrdlError::InvalidInput(format!(
                        "format spec is only allowed for numeric placeholders: {{{inner}}}"
                    )));
                }
                sanitize_file_name(&raw, meta.filename_chars)
            }
        };
        out.push_str(&value);
    }
    if out.trim().is_empty() {
        return Err(CrdlError::InvalidInput(
            "output template yields an empty path".into(),
        ));
    }
    Ok(out)
}

fn format_number(number: i64, spec: &str) -> Result<String> {
    // Supports width specs such as "02", "2", "03d" and "0>3".
    let cleaned = spec.trim().trim_end_matches('d');
    let width_spec = cleaned
        .trim_start_matches('0')
        .trim_start_matches('>')
        .trim_start_matches('0');
    let width: usize = if width_spec.is_empty() {
        if cleaned.contains('0') {
            cleaned.matches('0').count()
        } else {
            0
        }
    } else {
        width_spec.parse().map_err(|_| {
            CrdlError::InvalidInput(format!("invalid format spec :{spec} in output template"))
        })?
    };
    if width > 12 {
        return Err(CrdlError::InvalidInput(format!(
            "format width :{spec} in output template is too large"
        )));
    }
    Ok(format!("{number:0width$}"))
}

/// ISO 639-2/B code for Matroska/FFmpeg from a Crunchyroll locale such as
/// `de-DE` or `ja-JP`. Unknown locales fall back to `und`.
pub fn iso639_2(locale: &str) -> &'static str {
    let primary = locale
        .split(['-', '_'])
        .next()
        .unwrap_or(locale)
        .to_ascii_lowercase();
    match primary.as_str() {
        "ja" => "jpn",
        "de" => "ger",
        "en" => "eng",
        "es" => "spa",
        "fr" => "fre",
        "it" => "ita",
        "pt" => "por",
        "ru" => "rus",
        "ar" => "ara",
        "hi" => "hin",
        "zh" => "chi",
        "ko" => "kor",
        "nl" => "dut",
        "pl" => "pol",
        "tr" => "tur",
        "sv" => "swe",
        "no" | "nb" | "nn" => "nor",
        "da" => "dan",
        "fi" => "fin",
        "cs" => "cze",
        "hu" => "hun",
        "ro" => "rum",
        "el" => "gre",
        "he" => "heb",
        "th" => "tha",
        "vi" => "vie",
        "id" => "ind",
        "ms" => "may",
        "tl" => "tgl",
        "uk" => "ukr",
        "bg" => "bul",
        "hr" => "hrv",
        "sr" => "srp",
        "sk" => "slo",
        "sl" => "slv",
        "ca" => "cat",
        "gl" => "glg",
        "eu" => "baq",
        "ta" => "tam",
        "te" => "tel",
        "ml" => "mal",
        "kn" => "kan",
        "mr" => "mar",
        "bn" => "ben",
        "gu" => "guj",
        "pa" => "pan",
        "ur" => "urd",
        "fa" => "per",
        "sw" => "swa",
        "af" => "afr",
        "is" => "ice",
        "lt" => "lit",
        "lv" => "lav",
        "et" => "est",
        "ga" => "gle",
        "cy" => "wel",
        "ne" => "nep",
        "si" => "sin",
        "km" => "khm",
        "lo" => "lao",
        "my" => "bur",
        "kk" => "kaz",
        "uz" => "uzb",
        "az" => "aze",
        "hy" => "arm",
        "ka" => "geo",
        "mn" => "mon",
        "am" => "amh",
        "yo" => "yor",
        "ig" => "ibo",
        "ha" => "hau",
        "zu" => "zul",
        "xh" => "xho",
        _ => "und",
    }
}

/// Language in which track names are written to the MKV.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TrackNameLang {
    /// English names, e.g. `German (de-DE)`.
    #[default]
    #[serde(alias = "en")]
    #[value(alias = "en")]
    English,
    /// German names, e.g. `Deutsch (de-DE)`.
    #[serde(alias = "de")]
    #[value(alias = "de")]
    German,
    /// Each language in its own name, e.g. `日本語 (ja-JP)`, `Deutsch (de-DE)`.
    Native,
}

impl TrackNameLang {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::English => "english",
            Self::German => "german",
            Self::Native => "native",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::English => Self::German,
            Self::German => Self::Native,
            Self::Native => Self::English,
        }
    }
}

/// Display name of a language for track titles; empty for unknown locales.
pub fn language_name(locale: &str, lang: TrackNameLang) -> &'static str {
    let primary = locale
        .split(['-', '_'])
        .next()
        .unwrap_or(locale)
        .to_ascii_lowercase();
    let (english, german, native) = match primary.as_str() {
        "ja" => ("Japanese", "Japanisch", "日本語"),
        "de" => ("German", "Deutsch", "Deutsch"),
        "en" => ("English", "Englisch", "English"),
        "es" => ("Spanish", "Spanisch", "Español"),
        "fr" => ("French", "Französisch", "Français"),
        "it" => ("Italian", "Italienisch", "Italiano"),
        "pt" => ("Portuguese", "Portugiesisch", "Português"),
        "ru" => ("Russian", "Russisch", "Русский"),
        "ar" => ("Arabic", "Arabisch", "العربية"),
        "hi" => ("Hindi", "Hindi", "हिन्दी"),
        "zh" => ("Chinese", "Chinesisch", "中文"),
        "ko" => ("Korean", "Koreanisch", "한국어"),
        "nl" => ("Dutch", "Niederländisch", "Nederlands"),
        "pl" => ("Polish", "Polnisch", "Polski"),
        "tr" => ("Turkish", "Türkisch", "Türkçe"),
        "sv" => ("Swedish", "Schwedisch", "Svenska"),
        "no" | "nb" | "nn" => ("Norwegian", "Norwegisch", "Norsk"),
        "da" => ("Danish", "Dänisch", "Dansk"),
        "fi" => ("Finnish", "Finnisch", "Suomi"),
        "cs" => ("Czech", "Tschechisch", "Čeština"),
        "hu" => ("Hungarian", "Ungarisch", "Magyar"),
        "ro" => ("Romanian", "Rumänisch", "Română"),
        "el" => ("Greek", "Griechisch", "Ελληνικά"),
        "he" => ("Hebrew", "Hebräisch", "עברית"),
        "th" => ("Thai", "Thailändisch", "ไทย"),
        "vi" => ("Vietnamese", "Vietnamesisch", "Tiếng Việt"),
        "id" => ("Indonesian", "Indonesisch", "Bahasa Indonesia"),
        "ms" => ("Malay", "Malaiisch", "Bahasa Melayu"),
        "tl" => ("Tagalog", "Tagalog", "Tagalog"),
        "uk" => ("Ukrainian", "Ukrainisch", "Українська"),
        _ => ("", "", ""),
    };
    match lang {
        TrackNameLang::English => english,
        TrackNameLang::German => german,
        TrackNameLang::Native => native,
    }
}

pub fn track_title(locale: &str, lang: TrackNameLang) -> String {
    let name = language_name(locale, lang);
    if name.is_empty() {
        locale.to_string()
    } else {
        format!("{name} ({locale})")
    }
}

/// Parses ISO 8601 durations such as `PT24M30.5S` from MPD periods.
pub fn parse_iso8601_duration(input: &str) -> Option<f64> {
    let text = input.trim();
    let rest = text.strip_prefix('P')?;
    let mut total = 0.0f64;
    let mut number = String::new();
    let mut in_time = false;
    for ch in rest.chars() {
        match ch {
            'T' => {
                in_time = true;
                number.clear();
            }
            '0'..='9' | '.' => number.push(ch),
            'D' if !in_time => {
                total += number.parse::<f64>().ok()? * 86400.0;
                number.clear();
            }
            'H' if in_time => {
                total += number.parse::<f64>().ok()? * 3600.0;
                number.clear();
            }
            'M' if in_time => {
                total += number.parse::<f64>().ok()? * 60.0;
                number.clear();
            }
            'S' if in_time => {
                total += number.parse::<f64>().ok()?;
                number.clear();
            }
            'W' => {
                total += number.parse::<f64>().ok()? * 604800.0;
                number.clear();
            }
            _ => return None,
        }
    }
    Some(total)
}

/// Upper bound for a server-requested `Retry-After`, so that a broken or
/// hostile header cannot stall the queue for days. Crunchyroll's longer limits
/// ask for several hours, so this must not be shorter than a day.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Parses a `Retry-After` header value: either delay seconds (`"120"`) or an
/// HTTP date (`"Wed, 21 Oct 2026 07:28:00 GMT"`), relative to `now`.
/// The result is capped at [`MAX_RETRY_AFTER`]; invalid values yield `None`.
pub fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    let wait = if let Ok(secs) = value.parse::<u64>() {
        Duration::from_secs(secs)
    } else {
        let at = httpdate::parse_http_date(value).ok()?;
        at.duration_since(now).unwrap_or(Duration::ZERO)
    };
    Some(wait.min(MAX_RETRY_AFTER))
}

/// Reads the `Retry-After` header of a response, if present and valid.
pub fn retry_after_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after(value, SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_retry_after_seconds_and_http_dates() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            parse_retry_after("120", now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(parse_retry_after(" 0 ", now), Some(Duration::ZERO));
        let in_90s = httpdate::fmt_http_date(now + Duration::from_secs(90));
        assert_eq!(
            parse_retry_after(&in_90s, now),
            Some(Duration::from_secs(90))
        );
        let past = httpdate::fmt_http_date(now - Duration::from_secs(30));
        assert_eq!(parse_retry_after(&past, now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("999999", now), Some(MAX_RETRY_AFTER));
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("-5", now), None);
    }

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("45").unwrap(), Duration::from_secs(45));
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("").is_err());
    }

    #[test]
    fn template_rendering_sanitizes_values_and_pads_numbers() {
        let meta = OutputMeta {
            series: "My: Series?",
            season: 1,
            season_title: "Arise: Part 2",
            episode: 3.into(),
            title: "Episode / One",
            series_id: "GSERIES",
            season_id: "SSEASON",
            episode_id: "GEPISODE",
            quality: "1080p",
            filename_chars: FilenameChars::Windows,
        };
        let rendered = render_output_template(
            "{series}/Season {season:02}/{episode:02} - {title}.mkv",
            &meta,
        )
        .unwrap();
        assert_eq!(rendered, "My_ Series_/Season 01/03 - Episode _ One.mkv");
        assert_eq!(
            render_output_template("{season_title}/{title}", &meta).unwrap(),
            "Arise_ Part 2/Episode _ One"
        );
        assert!(render_output_template("{unknown}", &meta).is_err());
        assert!(render_output_template("{series", &meta).is_err());
    }

    #[test]
    fn language_codes_and_names() {
        assert_eq!(iso639_2("de-DE"), "ger");
        assert_eq!(iso639_2("ja-JP"), "jpn");
        assert_eq!(iso639_2("en-US"), "eng");
        assert_eq!(iso639_2("xx-YY"), "und");
        assert_eq!(language_name("de-DE", TrackNameLang::English), "German");
        assert_eq!(language_name("de-DE", TrackNameLang::German), "Deutsch");
        assert_eq!(
            track_title("ja-JP", TrackNameLang::English),
            "Japanese (ja-JP)"
        );
        assert_eq!(
            track_title("ja-JP", TrackNameLang::German),
            "Japanisch (ja-JP)"
        );
        assert_eq!(
            track_title("ja-JP", TrackNameLang::Native),
            "日本語 (ja-JP)"
        );
        assert_eq!(track_title("xx-YY", TrackNameLang::German), "xx-YY");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_file_names_keep_everything_linux_allows() {
        let native = |s: &str| sanitize_file_name(s, FilenameChars::Native);
        assert_eq!(native("Re:ZERO, Are You?"), "Re:ZERO, Are You?");
        assert_eq!(native("To be continued..."), "To be continued...");
        assert_eq!(native("a/b\u{0}c"), "a_b_c");
        for reserved in ["", " ", ".", ".."] {
            assert_eq!(native(reserved), "Untitled");
        }
        assert_eq!(sanitize_component("Re:ZERO, Are You?"), "Re_ZERO, Are You_");
    }

    #[test]
    fn episode_numbers_parse_order_and_format() {
        let number = |s: &str| s.parse::<EpisodeNumber>().unwrap();
        assert_eq!(number("7"), EpisodeNumber::from(7));
        assert_eq!(number("7.50"), number("7.5"));
        assert!(number("7") < number("7.5") && number("7.5") < number("8"));
        assert_eq!(format!("{:02}", number("7.5")), "07.5");
        assert_eq!(number("12.05").to_string(), "12.05");
        for invalid in ["", "SP1", "-1", "1.234", "1.", "99999999999"] {
            assert!(invalid.parse::<EpisodeNumber>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn season_titles_lose_only_variant_and_range_suffixes() {
        for (title, expected) in [
            ("Solo Leveling (Korean Version)", "Solo Leveling"),
            ("Elbaph (1156-current)", "Elbaph"),
            ("Arc (1-61) (English Dub)", "Arc"),
            ("Movie (Recap)", "Movie (Recap)"),
            ("(Korean Version)", "(Korean Version)"),
        ] {
            assert_eq!(clean_season_title(title), expected);
        }
    }

    #[test]
    fn iso_duration() {
        assert_eq!(parse_iso8601_duration("PT24M0.5S").unwrap(), 1440.5);
        assert_eq!(parse_iso8601_duration("PT1H2M3S").unwrap(), 3723.0);
        assert!(parse_iso8601_duration("nope").is_none());
    }

    #[test]
    fn format_number_variants() {
        let meta = OutputMeta {
            series: "S",
            season: 12,
            season_title: "",
            episode: "4.5".parse().unwrap(),
            title: "T",
            series_id: "1",
            season_id: "2",
            episode_id: "3",
            quality: "1080p",
            filename_chars: FilenameChars::Windows,
        };
        assert_eq!(
            render_output_template("{season:03} {episode:2}", &meta).unwrap(),
            "012 04.5"
        );
        assert_eq!(
            render_output_template("{season_title}", &meta).unwrap(),
            "Season 12"
        );
    }

    #[test]
    fn season_spec_parses_matches_validates_and_displays() {
        let s1: SeasonSpec = "1".parse().unwrap();
        assert_eq!(s1, SeasonSpec::single(1));
        assert_eq!(s1.is_single(), Some(1));
        assert!(s1.matches(1));
        assert!(!s1.matches(2));
        assert_eq!(s1.to_string(), "1");

        let multi: SeasonSpec = "1,3-5".parse().unwrap();
        assert_eq!(multi.is_single(), None);
        assert!(multi.matches(1));
        assert!(!multi.matches(2));
        assert!(multi.matches(3));
        assert!(multi.matches(4));
        assert!(multi.matches(5));
        assert!(!multi.matches(6));
        assert_eq!(multi.to_string(), "1,3-5");

        let eq_range: SeasonSpec = "2-2".parse().unwrap();
        assert_eq!(eq_range.is_single(), Some(2));
        assert!(eq_range.matches(2));

        assert!(SeasonSpec::single(0).validate().is_err());
        assert!(SeasonSpec::single(-1).validate().is_err());
        for bad in ["", "0", "-1", "3-1", "1,,2", "1-2-3", "abc", "1-"] {
            assert!(bad.parse::<SeasonSpec>().is_err(), "{bad}");
        }
    }

    #[test]
    fn episode_spec_parses_matches_validates_and_displays() {
        let ep = |s: &str| s.parse::<EpisodeNumber>().unwrap();

        let single: EpisodeSpec = "7.5".parse().unwrap();
        assert_eq!(single, EpisodeSpec::single(ep("7.5")));
        assert_eq!(single.is_single(), Some(ep("7.5")));
        assert!(single.matches(ep("7.5")));
        assert!(!single.matches(ep("7")));
        assert_eq!(single.to_string(), "7.5");

        let complex: EpisodeSpec = "1-3,7.5,10-12".parse().unwrap();
        assert_eq!(complex.is_single(), None);
        assert!(complex.matches(ep("1")));
        assert!(complex.matches(ep("2.5")));
        assert!(complex.matches(ep("3")));
        assert!(!complex.matches(ep("4")));
        assert!(complex.matches(ep("7.5")));
        assert!(complex.matches(ep("10")));
        assert!(complex.matches(ep("12")));
        assert!(!complex.matches(ep("13")));
        assert_eq!(complex.to_string(), "1-3,7.5,10-12");

        assert!(EpisodeSpec::single(EpisodeNumber::from(0))
            .validate()
            .is_err());
        for bad in ["", "0", "0-5", "10-5", "1,,2", "1-2-3", "SP1", "1-"] {
            assert!(bad.parse::<EpisodeSpec>().is_err(), "{bad}");
        }
    }

    #[test]
    fn format_bytes_and_speed_outputs() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(512 * 1024), "512 KB");
        assert_eq!(format_bytes((142.3 * 1024.0 * 1024.0) as u64), "142.3 MB");
        assert_eq!(
            format_bytes((1.24 * 1024.0 * 1024.0 * 1024.0) as u64),
            "1.24 GB"
        );

        assert_eq!(format_bytes_speed(0.0), "0 B/s");
        assert_eq!(format_bytes_speed(-5.0), "0 B/s");
        assert_eq!(format_bytes_speed(f64::NAN), "0 B/s");
        assert_eq!(format_bytes_speed(512.0), "512 B/s");
        assert_eq!(format_bytes_speed(840.0 * 1024.0), "840 KB/s");
        assert_eq!(format_bytes_speed(12.4 * 1024.0 * 1024.0), "12.4 MB/s");
        assert_eq!(
            format_bytes_speed(1.25 * 1024.0 * 1024.0 * 1024.0),
            "1.25 GB/s"
        );
    }

    #[test]
    fn expand_tilde_handles_unix_and_windows_separators() {
        let home = Path::new("/home/tester");
        assert_eq!(expand_tilde_with("~", Some(home), false), home);
        assert_eq!(
            expand_tilde_with("~/anime/show", Some(home), false),
            home.join("anime/show")
        );
        // Backslash after ~ is only treated as a separator on Windows.
        assert_eq!(
            expand_tilde_with(r"~\anime", Some(home), false),
            PathBuf::from(r"~\anime")
        );
        assert_eq!(
            expand_tilde_with(r"~\anime", Some(home), true),
            home.join("anime")
        );
        assert_eq!(
            expand_tilde_with("~/anime", Some(home), true),
            home.join("anime")
        );
        assert_eq!(
            expand_tilde_with("~/anime", None, false),
            PathBuf::from("~/anime")
        );
        assert_eq!(
            expand_tilde_with("/abs/path", Some(home), false),
            PathBuf::from("/abs/path")
        );

        if let Some(actual_home) = home_dir() {
            assert_eq!(expand_tilde("~"), actual_home);
            assert_eq!(expand_tilde("~/sub"), actual_home.join("sub"));
        }
    }

    #[test]
    fn find_in_path_locates_unix_and_windows_extensions() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();

        let make_exec = |path: &Path| {
            std::fs::write(path, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        };

        let unix_bin = dir1.path().join("mytool");
        let win_exe = dir1.path().join("wintool.exe");
        let win_cmd = dir2.path().join("scripttool.cmd");
        let win_custom = dir2.path().join("customtool.ps1");
        make_exec(&unix_bin);
        make_exec(&win_exe);
        make_exec(&win_cmd);
        make_exec(&win_custom);

        let joined = std::env::join_paths([dir1.path(), dir2.path()]).unwrap();

        assert_eq!(
            find_in_path_env("mytool", &joined, None, false),
            Some(unix_bin.clone())
        );
        // Without Windows mode, .exe suffix is not appended automatically.
        assert_eq!(find_in_path_env("wintool", &joined, None, false), None);

        // In Windows mode, .exe/.cmd/.bat and PATHEXT entries are tried when no extension is given.
        assert_eq!(
            find_in_path_env("wintool", &joined, None, true),
            Some(win_exe.clone())
        );
        assert_eq!(
            find_in_path_env("scripttool", &joined, None, true),
            Some(win_cmd)
        );
        assert_eq!(
            find_in_path_env(
                "customtool",
                &joined,
                Some(std::ffi::OsStr::new(".PS1;.EXE")),
                true
            ),
            Some(win_custom)
        );
        // Explicit extension matches directly.
        assert_eq!(
            find_in_path_env("wintool.exe", &joined, None, true),
            Some(win_exe)
        );
        assert_eq!(
            find_in_path_env("nonexistent_bin_xyz", &joined, None, true),
            None
        );
        assert_eq!(find_in_path("crdl_nonexistent_binary_999999"), None);
    }
}

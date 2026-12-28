use std::{
    collections::HashSet,
    ffi::OsString,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::process::Command;

use crate::{
    config::Config,
    error::{CrdlError, Result},
    util::{
        expand_tilde, find_in_path, iso639_2, same_locale, track_title, EpisodeNumber,
        TrackNameLang,
    },
};

#[derive(Debug, Clone)]
pub struct AudioInput {
    pub path: PathBuf,
    pub locale: String,
    /// Main language: marked as the default audio track (order is kept).
    pub is_main: bool,
}

#[derive(Debug, Clone)]
pub struct SubtitleInput {
    pub path: PathBuf,
    pub locale: String,
    /// `ass`, `vtt` or another FFmpeg subtitle codec.
    pub format: String,
    pub is_cc: bool,
    /// Dub-specific Signs & Songs / forced subtitle track.
    pub is_forced: bool,
    /// Main subtitle language (only for regular full subtitles, not CC/forced).
    pub is_main: bool,
}

#[derive(Debug, Clone, Default)]
pub struct EpisodeMetadata {
    pub series_title: String,
    pub series_id: String,
    pub season_id: String,
    pub episode_id: String,
    pub title: String,
    pub description: String,
    pub season_number: i32,
    pub episode_number: EpisodeNumber,
    /// Original air date (RFC 3339 or `YYYY-MM-DD`); written as the date tag.
    pub air_date: String,
    /// Languages of a differently cut version saved as its own file; empty for
    /// the episode itself.
    pub cut: String,
}

#[derive(Debug, Clone)]
pub struct MuxRequest {
    pub video: PathBuf,
    pub audios: Vec<AudioInput>,
    pub subtitles: Vec<SubtitleInput>,
    pub output: PathBuf,
    pub metadata: EpisodeMetadata,
    pub attachments: Vec<PathBuf>,
    pub track_name_lang: TrackNameLang,
    pub ffmpeg: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapter {
    pub title: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct MuxExtras {
    pub chapters: Vec<Chapter>,
    /// Attached as `cover.<ext>`: the series poster, or the episode still if there is none.
    pub cover: Option<PathBuf>,
    /// Attached as `cover_land.<ext>` (Matroska's landscape cover): the episode still.
    pub cover_land: Option<PathBuf>,
}

/// Locates FFmpeg (explicitly configured or in `PATH`) and returns an
/// absolute path. Returns a clear error with an installation hint.
pub fn resolve_ffmpeg(config: &Config) -> Result<PathBuf> {
    let configured = config.ffmpeg.trim();
    if !configured.is_empty() {
        let path = crate::util::expand_tilde(configured);
        if !path.is_file() {
            return Err(CrdlError::Mux(format!(
                "Configured FFmpeg {} does not exist or is not a file. \
                 Installation on CachyOS/Arch: sudo pacman -S ffmpeg",
                path.display()
            )));
        }
        return Ok(path);
    }
    find_in_path("ffmpeg").ok_or_else(|| {
        CrdlError::Mux(
            "FFmpeg was not found. Installation on CachyOS/Arch: \
             sudo pacman -S ffmpeg (or set the path via `ffmpeg` in config.toml)."
                .into(),
        )
    })
}

/// Checks whether FFmpeg is executable and returns the version line (for
/// `crdl doctor`/diagnostics).
pub async fn ffmpeg_version(ffmpeg: &Path) -> Result<String> {
    let output = Command::new(ffmpeg)
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| CrdlError::Mux(format!("Could not start FFmpeg {}: {e}", ffmpeg.display())))?;
    if !output.status.success() {
        return Err(CrdlError::Mux(format!(
            "FFmpeg {} responded with an error: {}",
            ffmpeg.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.lines().next().unwrap_or("ffmpeg").to_string())
}

/// Length of a media file in milliseconds as reported by FFmpeg, or `None` if
/// it cannot be determined.
pub async fn media_duration_ms(ffmpeg: &Path, media: &Path) -> Option<u64> {
    // Without an output file FFmpeg exits with an error, but prints the input's
    // properties first.
    let output = Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-i"])
        .arg(media)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    parse_ffmpeg_duration(&String::from_utf8_lossy(&output.stderr))
}

fn parse_ffmpeg_duration(log: &str) -> Option<u64> {
    let value = log
        .lines()
        .find_map(|l| l.trim_start().strip_prefix("Duration: "))?;
    let mut seconds = 0f64;
    for part in value.split(',').next()?.trim().split(':') {
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    (seconds > 0.0).then(|| (seconds * 1000.0).round() as u64)
}

pub fn subtitle_codec_for(format: &str) -> &'static str {
    let f = format.trim().to_ascii_lowercase();
    if f == "vtt" || f == "webvtt" {
        "srt"
    } else {
        "copy"
    }
}

pub fn attachment_mimetype(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("ttf") => "application/x-truetype-font",
        Some("otf") => "application/vnd.ms-opentype",
        Some("ttc") => "application/x-font-ttf",
        Some("woff") => "application/font-woff",
        Some("woff2") => "font/woff2",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

fn cover_filename(path: &Path, base: &str) -> String {
    let ext = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg") | None | Some("") => "jpg".to_string(),
        Some(ext) => ext.to_string(),
    };
    format!("{base}.{ext}")
}

fn escape_ffmetadata(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' | '=' | ';' | '#' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => {
                out.push('\\');
                out.push('\n');
            }
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// Builds FFmpeg `FFMETADATA1` chapter metadata from a slice of chapters.
/// Chapters are sorted by `start_ms`, invalid ranges (`end_ms <= start_ms`)
/// are skipped, and special characters in titles are escaped.
pub fn build_ffmetadata_chapters(chapters: &[Chapter]) -> String {
    let mut valid: Vec<&Chapter> = chapters.iter().filter(|c| c.end_ms > c.start_ms).collect();
    valid.sort_by_key(|c| (c.start_ms, c.end_ms));

    let mut out = String::from(";FFMETADATA1\n");
    for ch in valid {
        out.push_str("\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=");
        out.push_str(&ch.start_ms.to_string());
        out.push_str("\nEND=");
        out.push_str(&ch.end_ms.to_string());
        out.push_str("\ntitle=");
        out.push_str(&escape_ffmetadata(&ch.title));
        out.push('\n');
    }
    out
}

fn metadata_arg(key: &str, value: &str) -> String {
    format!("{key}={value}")
}

fn same_language(a: &str, b: &str) -> bool {
    let ca = iso639_2(a);
    let cb = iso639_2(b);
    if ca != "und" && cb != "und" {
        ca == cb
    } else {
        same_locale(a, b)
    }
}

/// Builds the complete FFmpeg argument list. Testable separately.
pub fn build_ffmpeg_args(req: &MuxRequest) -> Vec<OsString> {
    build_ffmpeg_args_with_extras(req, &MuxExtras::default(), None)
}

/// Builds the complete FFmpeg argument list with optional chapters metadata
/// input and cover art attachment.
pub fn build_ffmpeg_args_with_extras(
    req: &MuxRequest,
    extras: &MuxExtras,
    chapters_file: Option<&Path>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    fn push(args: &mut Vec<OsString>, s: impl AsRef<std::ffi::OsStr>) {
        args.push(s.as_ref().to_os_string());
    }

    push(&mut args, "-nostdin");
    push(&mut args, "-y");
    push(&mut args, "-hide_banner");
    push(&mut args, "-loglevel");
    push(&mut args, "error");
    // Keep the timestamps stored in the tracks. Otherwise FFmpeg shifts every
    // input by the start time it detects, and for Crunchyroll's audio it detects
    // 8.8 s instead of 0: the edit list is in 1/10,000,000 s but read as samples.
    // The audio then played that much too early.
    push(&mut args, "-copyts");
    push(&mut args, "-i");
    push(&mut args, req.video.as_os_str());
    for audio in &req.audios {
        push(&mut args, "-i");
        push(&mut args, audio.path.as_os_str());
    }
    for sub in &req.subtitles {
        push(&mut args, "-i");
        push(&mut args, sub.path.as_os_str());
    }
    let chapter_input_idx = if let Some(chapters_path) = chapters_file {
        let idx = 1 + req.audios.len() + req.subtitles.len();
        push(&mut args, "-f");
        push(&mut args, "ffmetadata");
        push(&mut args, "-i");
        push(&mut args, chapters_path.as_os_str());
        Some(idx)
    } else {
        None
    };

    // Explicit maps so that no unwanted stream from an input ends up in the output.
    push(&mut args, "-map");
    push(&mut args, "0:v:0");
    let audio_input_base = 1usize;
    for i in 0..req.audios.len() {
        push(&mut args, "-map");
        push(&mut args, format!("{}:a:0", audio_input_base + i));
    }
    let sub_input_base = 1 + req.audios.len();
    for j in 0..req.subtitles.len() {
        push(&mut args, "-map");
        push(&mut args, format!("{}:s:0", sub_input_base + j));
    }

    push(&mut args, "-c:v");
    push(&mut args, "copy");
    if !req.audios.is_empty() {
        push(&mut args, "-c:a");
        push(&mut args, "copy");
    }
    for (j, sub) in req.subtitles.iter().enumerate() {
        push(&mut args, format!("-c:s:{j}"));
        push(&mut args, subtitle_codec_for(&sub.format));
    }

    if let Some(idx) = chapter_input_idx {
        // Strip global and stream metadata from inputs, but leave chapter
        // metadata intact so chapter titles from the ffmetadata file survive.
        push(&mut args, "-map_metadata:g");
        push(&mut args, "-1");
        push(&mut args, "-map_metadata:s");
        push(&mut args, "-1");
        push(&mut args, "-map_chapters");
        push(&mut args, idx.to_string());
    } else {
        push(&mut args, "-map_metadata");
        push(&mut args, "-1");
    }
    push(&mut args, "-disposition:v:0");
    push(&mut args, "default");

    // Main audio track: first one with is_main, else the first overall.
    let default_audio = req
        .audios
        .iter()
        .position(|a| a.is_main)
        .or(if req.audios.is_empty() { None } else { Some(0) });
    for (i, _audio) in req.audios.iter().enumerate() {
        push(&mut args, format!("-disposition:a:{i}"));
        push(
            &mut args,
            if Some(i) == default_audio {
                "default"
            } else {
                "0"
            },
        );
    }
    // Main subtitle track: first regular full one (not CC, not forced) with
    // is_main, else the first regular full one overall. CC tracks are never
    // marked default or forced.
    // If the default audio track is already in the same language as the chosen
    // full subtitle track (e.g. German dub + German subs), leave full subtitles
    // off by default (`0`) so players do not auto-display dialogue subs over a
    // dub; if a matching-language forced Signs & Songs track exists, mark that
    // track `default+forced` so on-screen text is translated automatically.
    let default_audio_locale = default_audio.map(|i| req.audios[i].locale.as_str());
    let default_sub = req
        .subtitles
        .iter()
        .position(|s| s.is_main && !s.is_cc && !s.is_forced)
        .or_else(|| req.subtitles.iter().position(|s| !s.is_cc && !s.is_forced))
        .filter(|&sub_idx| {
            !default_audio_locale
                .is_some_and(|audio_loc| same_language(audio_loc, &req.subtitles[sub_idx].locale))
        });
    let default_forced = if default_sub.is_none() {
        default_audio_locale.and_then(|audio_loc| {
            req.subtitles
                .iter()
                .position(|s| s.is_forced && !s.is_cc && same_language(audio_loc, &s.locale))
        })
    } else {
        None
    };
    for (j, sub) in req.subtitles.iter().enumerate() {
        push(&mut args, format!("-disposition:s:{j}"));
        let disp = if Some(j) == default_forced {
            "default+forced"
        } else if sub.is_forced && !sub.is_cc {
            "forced"
        } else if Some(j) == default_sub {
            "default"
        } else {
            "0"
        };
        push(&mut args, disp);
    }

    for (i, audio) in req.audios.iter().enumerate() {
        push(&mut args, format!("-metadata:s:a:{i}"));
        push(&mut args, format!("language={}", iso639_2(&audio.locale)));
        push(&mut args, format!("-metadata:s:a:{i}"));
        push(
            &mut args,
            format!("title={}", track_title(&audio.locale, req.track_name_lang)),
        );
    }
    for (j, sub) in req.subtitles.iter().enumerate() {
        push(&mut args, format!("-metadata:s:s:{j}"));
        push(&mut args, format!("language={}", iso639_2(&sub.locale)));
        push(&mut args, format!("-metadata:s:s:{j}"));
        let mut title = track_title(&sub.locale, req.track_name_lang);
        if sub.is_cc {
            title.push_str(" [CC]");
        } else if sub.is_forced {
            title.push_str(" [Signs & Songs]");
        }
        push(&mut args, format!("title={title}"));
    }

    let meta = &req.metadata;
    let mut global = |key: &str, value: &str| {
        if !value.trim().is_empty() {
            args.push(OsString::from("-metadata:g"));
            args.push(OsString::from(metadata_arg(key, value.trim())));
        }
    };
    global("title", &meta.title);
    global("show", &meta.series_title);
    global("series", &meta.series_title);
    global("season_number", &meta.season_number.to_string());
    global("episode_number", &meta.episode_number.to_string());
    global("episode_sort", &meta.episode_number.to_string());
    global("description", &meta.description);
    global("synopsis", &meta.description);
    global("date", meta.air_date.get(..10).unwrap_or(&meta.air_date));
    global("series_id", &meta.series_id);
    global("season_id", &meta.season_id);
    global("episode_id", &meta.episode_id);
    global("cut", &meta.cut);

    // Fonts/attachments (e.g. for ASS subtitles).
    for (i, attachment) in req.attachments.iter().enumerate() {
        push(&mut args, "-attach");
        push(&mut args, attachment.as_os_str());
        push(&mut args, format!("-metadata:s:t:{i}"));
        push(
            &mut args,
            format!("mimetype={}", attachment_mimetype(attachment)),
        );
        push(&mut args, format!("-metadata:s:t:{i}"));
        let name = attachment
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("attachment-{i}"));
        push(&mut args, format!("filename={name}"));
    }

    let covers = [(&extras.cover, "cover"), (&extras.cover_land, "cover_land")];
    let covers = covers
        .iter()
        .filter_map(|(path, base)| path.as_ref().map(|p| (p, *base)));
    for (idx, (cover_path, base)) in covers.enumerate() {
        let idx = req.attachments.len() + idx;
        push(&mut args, "-attach");
        push(&mut args, cover_path.as_os_str());
        push(&mut args, format!("-metadata:s:t:{idx}"));
        push(
            &mut args,
            format!("mimetype={}", attachment_mimetype(cover_path)),
        );
        push(&mut args, format!("-metadata:s:t:{idx}"));
        push(
            &mut args,
            format!("filename={}", cover_filename(cover_path, base)),
        );
    }

    push(&mut args, "-max_muxing_queue_size");
    push(&mut args, "4096");
    push(&mut args, "-f");
    push(&mut args, "matroska");
    push(&mut args, req.output.as_os_str());
    args
}

/// Runs the muxing. On error, a possibly created output file is removed and
/// FFmpeg's error output (truncated) is returned.
/// Removes a temporary file, also when muxing is cancelled.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub async fn mux_episode(req: &MuxRequest) -> Result<()> {
    mux_episode_with_extras(req, &MuxExtras::default()).await
}

pub async fn mux_episode_with_extras(req: &MuxRequest, extras: &MuxExtras) -> Result<()> {
    if req.video.as_os_str().is_empty() || !req.video.is_file() {
        return Err(CrdlError::Mux(format!(
            "Video input file missing: {}",
            req.video.display()
        )));
    }
    for audio in &req.audios {
        if !audio.path.is_file() {
            return Err(CrdlError::Mux(format!(
                "Audio input file missing: {}",
                audio.path.display()
            )));
        }
    }
    for sub in &req.subtitles {
        if !sub.path.is_file() {
            return Err(CrdlError::Mux(format!(
                "Subtitle input file missing: {}",
                sub.path.display()
            )));
        }
    }
    for att in &req.attachments {
        if !att.is_file() {
            return Err(CrdlError::InvalidInput(format!(
                "Attachment/font {} does not exist (check `attachments` in config.toml or --attachment)",
                att.display()
            )));
        }
    }
    for cover in extras.cover.iter().chain(&extras.cover_land) {
        if !cover.is_file() {
            return Err(CrdlError::InvalidInput(format!(
                "Cover image {} does not exist or is not a file",
                cover.display()
            )));
        }
    }
    if let Some(parent) = req.output.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                CrdlError::Mux(format!(
                    "Could not create output directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
    }

    let mut _chapters_cleanup: Option<RemoveOnDrop> = None;
    let chapters_path = if extras.chapters.iter().any(|c| c.end_ms > c.start_ms) {
        let meta_path = Path::new(".")
            .join(&req.output)
            .with_file_name(format!(".crdl-{}.ffmeta", uuid::Uuid::new_v4()));
        _chapters_cleanup = Some(RemoveOnDrop(meta_path.clone()));
        let content = build_ffmetadata_chapters(&extras.chapters);
        tokio::fs::write(&meta_path, content).await.map_err(|e| {
            CrdlError::Mux(format!(
                "Could not write temporary chapter metadata {}: {e}",
                meta_path.display()
            ))
        })?;
        Some(meta_path)
    } else {
        None
    };

    // Write to a temporary file first, so that an interrupted run never leaves
    // an incomplete file under the final name.
    // The leading "." keeps FFmpeg from reading "Re:ZERO/..." as a protocol; it
    // has no effect on absolute paths.
    let partial = Path::new(".")
        .join(&req.output)
        .with_file_name(format!(".crdl-{}.part", uuid::Uuid::new_v4()));
    let _cleanup = RemoveOnDrop(partial.clone());
    let args = build_ffmpeg_args_with_extras(
        &MuxRequest {
            output: partial.clone(),
            ..req.clone()
        },
        extras,
        chapters_path.as_deref(),
    );
    let output = Command::new(&req.ffmpeg)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| {
            CrdlError::Mux(format!(
                "Could not start FFmpeg {}: {e}",
                req.ffmpeg.display()
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let trimmed = stderr.trim();
        let snippet: String = if trimmed.chars().count() > 2500 {
            trimmed
                .chars()
                .rev()
                .take(2500)
                .collect::<String>()
                .chars()
                .rev()
                .collect()
        } else {
            trimmed.to_string()
        };
        return Err(CrdlError::Mux(format!(
            "FFmpeg muxing failed (exit {}): {}",
            output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into()),
            if snippet.is_empty() {
                "no error output"
            } else {
                &snippet
            }
        )));
    }
    if !partial.is_file() {
        return Err(CrdlError::Mux(format!(
            "FFmpeg reported success, but {} was not created",
            partial.display()
        )));
    }
    tokio::fs::rename(&partial, &req.output)
        .await
        .map_err(|e| {
            CrdlError::Mux(format!(
                "Could not move the finished file to {}: {e}",
                req.output.display()
            ))
        })?;
    Ok(())
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn extract_inline_fn_tags(line: &str, add_font: &mut impl FnMut(&str)) {
    let mut rest = line;
    while let Some(open) = rest.find('{') {
        let after_open = &rest[open + 1..];
        let (block, next_rest) = match after_open.find('}') {
            Some(close) => (&after_open[..close], &after_open[close + 1..]),
            None => (after_open, ""),
        };
        let mut tags = block;
        while let Some(bs) = tags.find('\\') {
            let after_bs = &tags[bs + 1..];
            let end = after_bs.find('\\').unwrap_or(after_bs.len());
            let tag = &after_bs[..end];
            if let Some(font) = strip_ascii_prefix_ignore_case(tag, "fn") {
                add_font(font);
            }
            tags = &after_bs[end..];
        }
        rest = next_rest;
    }
}

/// Extracts deduplicated font names referenced by an ASS/SSA subtitle file
/// (from `[V4+ Styles]` / `[V4 Styles]` `Style:` rows and `[Events]` `Dialogue:`
/// inline `\fn` override tags).
pub fn extract_ass_fonts(ass_bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(ass_bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Other,
        Styles,
        Events,
    }

    let mut section = Section::Other;
    let mut fontname_col: Option<usize> = None;
    let mut seen: HashSet<String> = HashSet::new();
    let mut fonts: Vec<String> = Vec::new();

    let mut add_font = |raw: &str| {
        let cleaned = raw.trim().trim_start_matches('@').trim();
        if cleaned.is_empty() {
            return;
        }
        let key = cleaned.to_lowercase();
        if seen.insert(key) {
            fonts.push(cleaned.to_string());
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line[1..line.len() - 1].trim();
            if header.eq_ignore_ascii_case("v4+ styles") || header.eq_ignore_ascii_case("v4 styles")
            {
                section = Section::Styles;
                fontname_col = None;
            } else if header.eq_ignore_ascii_case("events") {
                section = Section::Events;
            } else {
                section = Section::Other;
            }
            continue;
        }

        match section {
            Section::Styles => {
                if let Some(rest) = strip_ascii_prefix_ignore_case(line, "format:") {
                    fontname_col = rest
                        .split(',')
                        .position(|col| col.trim().eq_ignore_ascii_case("fontname"));
                } else if let Some(rest) = strip_ascii_prefix_ignore_case(line, "style:") {
                    if let Some(idx) = fontname_col {
                        if let Some(font) = rest.split(',').nth(idx) {
                            add_font(font);
                        }
                    }
                }
            }
            Section::Events => {
                if let Some(rest) = strip_ascii_prefix_ignore_case(line, "dialogue:") {
                    extract_inline_fn_tags(rest, &mut add_font);
                }
            }
            Section::Other => {}
        }
    }

    fonts
}

const MAC_ROMAN_HIGH: [char; 128] = [
    'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é', 'è', 'ê', 'ë', 'í',
    'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û', 'ü', '†', '°', '¢', '£', '§', '•',
    '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ', 'Ø', '∞', '±', '≤', '≥', '¥', 'µ', '∂', '∑', '∏',
    'π', '∫', 'ª', 'º', 'Ω', 'æ', 'ø', '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«', '»', '…',
    '\u{00a0}', 'À', 'Ã', 'Õ', 'Œ', 'œ', '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ', 'Ÿ', '⁄',
    '€', '‹', '›', 'ﬁ', 'ﬂ', '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í', 'Î', 'Ï', 'Ì',
    'Ó', 'Ô', '\u{f8ff}', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚', '¸', '˝', '˛',
    'ˇ',
];

fn decode_mac_roman(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| {
            if b < 0x80 {
                b as char
            } else {
                MAC_ROMAN_HIGH[(b - 0x80) as usize]
            }
        })
        .collect()
}

fn is_sfnt_version(tag: &[u8; 4]) -> bool {
    tag == &[0x00, 0x01, 0x00, 0x00] || tag == b"OTTO" || tag == b"true"
}

fn read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

/// Reads Font Family (ID 1), Full Name (ID 4), and Typographic Family (ID 16)
/// entries from an SFNT (`.ttf`/`.otf`) or TrueType Collection (`.ttc`) `name`
/// table without loading the entire font file into memory.
pub fn read_sfnt_font_names(path: &Path) -> Vec<String> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let mut header = [0u8; 12];
    if read_exact_at(&mut file, 0, &mut header).is_err() {
        return Vec::new();
    }

    let tag: [u8; 4] = [header[0], header[1], header[2], header[3]];
    let sfnt_offsets: Vec<u64> = if &tag == b"ttcf" {
        let num_fonts = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
        let count = num_fonts.min(256);
        let mut raw_offsets = vec![0u8; count * 4];
        if read_exact_at(&mut file, 12, &mut raw_offsets).is_err() {
            return Vec::new();
        }
        raw_offsets
            .chunks_exact(4)
            .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]) as u64)
            .collect()
    } else if is_sfnt_version(&tag) {
        vec![0]
    } else {
        return Vec::new();
    };

    let mut seen_tables: HashSet<u64> = HashSet::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut names: Vec<String> = Vec::new();

    for sfnt_offset in sfnt_offsets {
        let mut offset_table = [0u8; 12];
        if read_exact_at(&mut file, sfnt_offset, &mut offset_table).is_err() {
            continue;
        }
        let sfnt_tag = [
            offset_table[0],
            offset_table[1],
            offset_table[2],
            offset_table[3],
        ];
        if !is_sfnt_version(&sfnt_tag) {
            continue;
        }
        let num_tables = u16::from_be_bytes([offset_table[4], offset_table[5]]) as usize;
        if num_tables == 0 || num_tables > 512 {
            continue;
        }

        let mut dir_bytes = vec![0u8; num_tables * 16];
        if read_exact_at(&mut file, sfnt_offset + 12, &mut dir_bytes).is_err() {
            continue;
        }

        let Some((table_offset, table_len)) = dir_bytes.chunks_exact(16).find_map(|rec| {
            if &rec[0..4] == b"name" {
                let off = u32::from_be_bytes([rec[8], rec[9], rec[10], rec[11]]) as u64;
                let len = u32::from_be_bytes([rec[12], rec[13], rec[14], rec[15]]) as usize;
                Some((off, len))
            } else {
                None
            }
        }) else {
            continue;
        };

        if !(6..=2 * 1024 * 1024).contains(&table_len) || !seen_tables.insert(table_offset) {
            continue;
        }

        let mut name_buf = vec![0u8; table_len];
        if read_exact_at(&mut file, table_offset, &mut name_buf).is_err() {
            continue;
        }

        let count = u16::from_be_bytes([name_buf[2], name_buf[3]]) as usize;
        let storage_offset = u16::from_be_bytes([name_buf[4], name_buf[5]]) as usize;
        if storage_offset > name_buf.len() {
            continue;
        }

        for i in 0..count {
            let Some(rec_start) = i.checked_mul(12).and_then(|v| v.checked_add(6)) else {
                break;
            };
            let Some(rec_end) = rec_start.checked_add(12) else {
                break;
            };
            if rec_end > name_buf.len() {
                break;
            }
            let rec = &name_buf[rec_start..rec_end];
            let platform_id = u16::from_be_bytes([rec[0], rec[1]]);
            let encoding_id = u16::from_be_bytes([rec[2], rec[3]]);
            let name_id = u16::from_be_bytes([rec[6], rec[7]]);
            let str_len = u16::from_be_bytes([rec[8], rec[9]]) as usize;
            let str_off = u16::from_be_bytes([rec[10], rec[11]]) as usize;

            if !matches!(name_id, 1 | 4 | 16) {
                continue;
            }
            let Some(start) = storage_offset.checked_add(str_off) else {
                continue;
            };
            let Some(end) = start.checked_add(str_len) else {
                continue;
            };
            if end > name_buf.len() {
                continue;
            }
            let raw = &name_buf[start..end];
            let decoded = match platform_id {
                3 => {
                    let units: Vec<u16> = raw
                        .chunks_exact(2)
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect();
                    String::from_utf16_lossy(&units)
                }
                1 if encoding_id == 0 => decode_mac_roman(raw),
                _ => continue,
            };
            let cleaned = decoded.trim_matches(|c: char| c == '\0' || c.is_whitespace());
            if !cleaned.is_empty() && seen_names.insert(cleaned.to_lowercase()) {
                names.push(cleaned.to_string());
            }
        }
    }

    names
}

fn normalize_font_key(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub(crate) fn is_supported_font_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("ttf" | "otf" | "ttc")
    )
}

pub(crate) fn collect_font_files(search_dirs: &[PathBuf]) -> Vec<PathBuf> {
    const MAX_DEPTH: usize = 5;
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_files: HashSet<PathBuf> = HashSet::new();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = Vec::new();

    for dir in search_dirs.iter().rev() {
        if dir.is_dir() {
            stack.push((dir.clone(), 0));
        }
    }

    while let Some((dir, depth)) = stack.pop() {
        let Ok(canon) = std::fs::canonicalize(&dir) else {
            continue;
        };
        if !visited_dirs.insert(canon) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let is_dir = ft.is_dir() || (ft.is_symlink() && path.is_dir());
            if is_dir {
                if depth < MAX_DEPTH {
                    subdirs.push(path);
                }
            } else {
                let is_file = ft.is_file() || (ft.is_symlink() && path.is_file());
                if is_file && is_supported_font_file(&path) {
                    let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if seen_files.insert(key) {
                        files.push(path);
                    }
                }
            }
        }
        subdirs.sort();
        for sub in subdirs.into_iter().rev() {
            stack.push((sub, depth + 1));
        }
    }

    files
}

/// Default user and system font directories searched by [`discover_font_files`].
pub fn default_font_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![expand_tilde("~/.config/crdl-rs/fonts")];

    if cfg!(windows) {
        let windir = std::env::var_os("WINDIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        dirs.push(windir.join("Fonts"));
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            dirs.push(
                PathBuf::from(local_app_data)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Fonts"),
            );
        }
    } else if cfg!(target_os = "macos") {
        dirs.push(expand_tilde("~/Library/Fonts"));
        dirs.push(PathBuf::from("/Library/Fonts"));
        dirs.push(PathBuf::from("/System/Library/Fonts"));
    } else {
        dirs.push(expand_tilde("~/.local/share/fonts"));
        dirs.push(PathBuf::from("/usr/share/fonts"));
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
    }

    dirs
}

/// Discovers local `.ttf`/`.otf`/`.ttc` font files matching the requested font
/// names in `extra_dirs` and default user/system font directories.
/// Returns `(found_paths, missing_font_names)`.
pub fn discover_font_files(
    font_names: &[String],
    extra_dirs: &[PathBuf],
) -> (Vec<PathBuf>, Vec<String>) {
    let mut seen_req: HashSet<String> = HashSet::new();
    let mut requested: Vec<(String, String, String)> = Vec::new();
    for raw in font_names {
        let cleaned = raw.trim().trim_start_matches('@').trim();
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_lowercase();
        if seen_req.insert(lower.clone()) {
            let norm = normalize_font_key(cleaned);
            requested.push((cleaned.to_string(), lower, norm));
        }
    }
    if requested.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut search_dirs: Vec<PathBuf> = extra_dirs.to_vec();
    search_dirs.extend(default_font_dirs());

    let candidates = collect_font_files(&search_dirs);
    let mut matched_req = vec![false; requested.len()];
    let mut found_paths: Vec<PathBuf> = Vec::new();

    for path in candidates {
        let sfnt_names = read_sfnt_font_names(&path);
        let mut file_matched = false;

        if !sfnt_names.is_empty() {
            let sfnt_lower: HashSet<String> = sfnt_names.iter().map(|n| n.to_lowercase()).collect();
            let sfnt_norm: HashSet<String> = sfnt_names
                .iter()
                .map(|n| normalize_font_key(n))
                .filter(|n| !n.is_empty())
                .collect();
            for (idx, (_, req_lower, req_norm)) in requested.iter().enumerate() {
                if sfnt_lower.contains(req_lower)
                    || (!req_norm.is_empty() && sfnt_norm.contains(req_norm))
                {
                    matched_req[idx] = true;
                    file_matched = true;
                }
            }
        } else if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let stem_norm = normalize_font_key(stem);
            if !stem_norm.is_empty() {
                for (idx, (_, _, req_norm)) in requested.iter().enumerate() {
                    if !req_norm.is_empty() && stem_norm == *req_norm {
                        matched_req[idx] = true;
                        file_matched = true;
                    }
                }
            }
        }

        if file_matched {
            found_paths.push(path);
        }
    }

    let missing = requested
        .into_iter()
        .enumerate()
        .filter_map(|(idx, (orig, _, _))| (!matched_req[idx]).then_some(orig))
        .collect();

    (found_paths, missing)
}

/// Writes the bytes of a subtitle file to `path`.
pub async fn write_subtitle_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
    }
    tokio::fs::write(path, bytes).await.map_err(|e| {
        CrdlError::Download(format!(
            "Could not write subtitle file {}: {e}",
            path.display()
        ))
    })
}

/// Reads the retry base from the config (for segment downloads).
pub fn segment_retry_base(config: &Config) -> std::time::Duration {
    config.segment_retry_base()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args_strings(req: &MuxRequest) -> Vec<String> {
        build_ffmpeg_args(req)
            .into_iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect()
    }

    fn sample_request() -> MuxRequest {
        MuxRequest {
            video: PathBuf::from("/tmp/v.mp4"),
            audios: vec![
                AudioInput {
                    path: PathBuf::from("/tmp/a_de.m4a"),
                    locale: "de-DE".into(),
                    is_main: true,
                },
                AudioInput {
                    path: PathBuf::from("/tmp/a_ja.m4a"),
                    locale: "ja-JP".into(),
                    is_main: false,
                },
            ],
            subtitles: vec![
                SubtitleInput {
                    path: PathBuf::from("/tmp/s_de.ass"),
                    locale: "de-DE".into(),
                    format: "ass".into(),
                    is_cc: false,
                    is_forced: false,
                    is_main: true,
                },
                SubtitleInput {
                    path: PathBuf::from("/tmp/s_en.vtt"),
                    locale: "en-US".into(),
                    format: "vtt".into(),
                    is_cc: false,
                    is_forced: false,
                    is_main: false,
                },
                SubtitleInput {
                    path: PathBuf::from("/tmp/cc_de.vtt"),
                    locale: "de-DE".into(),
                    format: "vtt".into(),
                    is_cc: true,
                    is_forced: false,
                    is_main: false,
                },
            ],
            output: PathBuf::from("/tmp/out.mkv"),
            metadata: EpisodeMetadata {
                series_title: "My Series".into(),
                series_id: "GSER".into(),
                season_id: "SSEA".into(),
                episode_id: "GEP".into(),
                title: "Episode 1".into(),
                description: "Description".into(),
                season_number: 2,
                episode_number: 5.into(),
                air_date: "2024-01-07T00:00:00Z".into(),
                cut: String::new(),
            },
            attachments: vec![PathBuf::from("/tmp/font.ttf")],
            track_name_lang: TrackNameLang::English,
            ffmpeg: PathBuf::from("ffmpeg"),
        }
    }

    #[test]
    fn builds_maps_tags_dispositions_and_metadata() {
        let req = sample_request();
        let args = args_strings(&req);
        let joined = args.join(" ");
        let pos = |needle: &str| {
            args.windows(needle.split(' ').count())
                .position(|w| w.join(" ") == needle)
                .unwrap_or_else(|| panic!("missing: {needle}"))
        };
        assert!(pos("-copyts") < pos("-i"));
        assert_eq!(pos("-map 0:v:0"), 18);
        assert!(joined.contains("-map 1:a:0 -map 2:a:0"));
        assert!(joined.contains("-map 3:s:0 -map 4:s:0 -map 5:s:0"));
        assert!(joined.contains("-c:v copy -c:a copy"));
        assert!(joined.contains("-c:s:0 copy -c:s:1 srt -c:s:2 srt"));
        // Main audio (index 0, de-DE) is default, second audio explicitly 0.
        assert!(joined.contains("-disposition:a:0 default -disposition:a:1 0"));
        // Default audio is already de-DE, so de-DE subtitles are NOT marked default.
        assert!(joined.contains("-disposition:s:0 0 -disposition:s:1 0 -disposition:s:2 0"));
        assert!(
            joined.contains("-metadata:s:a:0 language=ger -metadata:s:a:0 title=German (de-DE)")
        );
        assert!(
            joined.contains("-metadata:s:a:1 language=jpn -metadata:s:a:1 title=Japanese (ja-JP)")
        );
        assert!(
            joined.contains("-metadata:s:s:0 language=ger -metadata:s:s:0 title=German (de-DE)")
        );
        assert!(
            joined.contains("-metadata:s:s:1 language=eng -metadata:s:s:1 title=English (en-US)")
        );
        assert!(joined
            .contains("-metadata:s:s:2 language=ger -metadata:s:s:2 title=German (de-DE) [CC]"));
        assert!(joined.contains("-metadata:g title=Episode 1"));
        assert!(joined.contains("-metadata:g show=My Series"));
        assert!(joined.contains("-metadata:g season_number=2"));
        assert!(joined.contains("-metadata:g episode_number=5"));
        assert!(joined.contains("-metadata:g description=Description"));
        assert!(joined.contains("-attach /tmp/font.ttf"));
        assert!(joined.contains("-metadata:s:t:0 mimetype=application/x-truetype-font"));
        assert!(joined.contains("-metadata:s:t:0 filename=font.ttf"));
        assert!(joined.contains("-f matroska /tmp/out.mkv"));
    }

    #[test]
    fn track_names_follow_configured_language() {
        let mut req = sample_request();
        req.track_name_lang = TrackNameLang::German;
        let joined = args_strings(&req).join(" ");
        assert!(joined.contains("title=Deutsch (de-DE)"));
        assert!(joined.contains("title=Japanisch (ja-JP)"));
        assert!(joined.contains("title=Deutsch (de-DE) [CC]"));
        assert!(!joined.contains("title=German"));
    }

    #[test]
    fn fallback_defaults_when_no_main_flag_set() {
        let mut req = sample_request();
        req.audios[0].is_main = false;
        req.subtitles[0].is_main = false;
        // Default audio falls back to index 0 (de-DE), matching de-DE sub -> subs stay 0.
        let joined = args_strings(&req).join(" ");
        assert!(joined.contains("-disposition:a:0 default -disposition:a:1 0"));
        assert!(joined.contains("-disposition:s:0 0 -disposition:s:1 0 -disposition:s:2 0"));

        // When default audio is Japanese (ja-JP), German subtitles ARE marked default.
        req.audios.swap(0, 1);
        let joined_jp = args_strings(&req).join(" ");
        assert!(joined_jp.contains("-disposition:a:0 default -disposition:a:1 0"));
        assert!(
            joined_jp.contains("-disposition:s:0 default -disposition:s:1 0 -disposition:s:2 0")
        );
    }

    #[test]
    fn foreign_default_audio_marks_main_subtitles_default() {
        let mut req = sample_request();
        req.audios[0].is_main = false;
        req.audios[1].is_main = true; // ja-JP is default audio
        let joined = args_strings(&req).join(" ");
        assert!(joined.contains("-disposition:a:0 0 -disposition:a:1 default"));
        assert!(joined.contains("-disposition:s:0 default -disposition:s:1 0 -disposition:s:2 0"));
    }

    #[test]
    fn cc_only_never_default() {
        let mut req = sample_request();
        req.subtitles = vec![SubtitleInput {
            path: PathBuf::from("/tmp/cc.vtt"),
            locale: "de-DE".into(),
            format: "vtt".into(),
            is_cc: true,
            is_forced: false,
            is_main: true,
        }];
        let joined = args_strings(&req).join(" ");
        assert!(joined.contains("-disposition:s:0 0"));
    }

    #[test]
    fn forced_signs_and_songs_tracks_get_forced_and_default_with_matching_dub() {
        let mut req = sample_request();
        req.subtitles.insert(
            1,
            SubtitleInput {
                path: PathBuf::from("/tmp/s_de_signs.ass"),
                locale: "de-DE".into(),
                format: "ass".into(),
                is_cc: false,
                is_forced: true,
                is_main: false,
            },
        );
        // Default audio is de-DE -> full de-DE sub is 0, forced de-DE Signs & Songs is default+forced!
        let joined = args_strings(&req).join(" ");
        assert!(joined.contains(
            "-disposition:s:0 0 -disposition:s:1 default+forced -disposition:s:2 0 -disposition:s:3 0"
        ));
        assert!(joined.contains("title=German (de-DE) [Signs & Songs]"));

        // When default audio is ja-JP -> full de-DE sub is default, forced Signs & Songs is forced (not default).
        req.audios[0].is_main = false;
        req.audios[1].is_main = true;
        let joined_jp = args_strings(&req).join(" ");
        assert!(joined_jp.contains(
            "-disposition:s:0 default -disposition:s:1 forced -disposition:s:2 0 -disposition:s:3 0"
        ));
    }

    #[test]
    fn attachment_mime_types() {
        assert_eq!(
            attachment_mimetype(Path::new("a.ttf")),
            "application/x-truetype-font"
        );
        assert_eq!(
            attachment_mimetype(Path::new("a.OTF")),
            "application/vnd.ms-opentype"
        );
        assert_eq!(attachment_mimetype(Path::new("cover.jpg")), "image/jpeg");
        assert_eq!(attachment_mimetype(Path::new("cover.JPEG")), "image/jpeg");
        assert_eq!(attachment_mimetype(Path::new("cover.png")), "image/png");
        assert_eq!(attachment_mimetype(Path::new("cover.webp")), "image/webp");
        assert_eq!(
            attachment_mimetype(Path::new("a.bin")),
            "application/octet-stream"
        );
    }

    #[test]
    fn builds_ffmetadata_chapters_sorted_escaped_and_filtered() {
        let chapters = vec![
            Chapter {
                title: "Main = Part; #1\\2\nNext".into(),
                start_ms: 90_000,
                end_ms: 1_200_000,
            },
            Chapter {
                title: "Invalid Equal".into(),
                start_ms: 5_000,
                end_ms: 5_000,
            },
            Chapter {
                title: "Invalid Reversed".into(),
                start_ms: 10_000,
                end_ms: 9_000,
            },
            Chapter {
                title: "Intro".into(),
                start_ms: 0,
                end_ms: 90_000,
            },
        ];
        let meta = build_ffmetadata_chapters(&chapters);
        let expected = concat!(
            ";FFMETADATA1\n",
            "\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=90000\ntitle=Intro\n",
            "\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=90000\nEND=1200000\n",
            "title=Main \\= Part\\; \\#1\\\\2\\\nNext\n",
        );
        assert_eq!(meta, expected);
    }

    #[test]
    fn builds_ffmpeg_args_with_chapters_and_cover() {
        let req = sample_request();
        let extras = MuxExtras {
            chapters: vec![Chapter {
                title: "Intro".into(),
                start_ms: 0,
                end_ms: 1_000,
            }],
            cover: Some(PathBuf::from("/tmp/poster.jpeg")),
            cover_land: Some(PathBuf::from("/tmp/still.webp")),
        };
        let args: Vec<String> =
            build_ffmpeg_args_with_extras(&req, &extras, Some(Path::new("/tmp/chapters.ffmeta")))
                .into_iter()
                .map(|a| a.to_string_lossy().to_string())
                .collect();
        let joined = args.join(" ");
        // Inputs: 0=video, 1..2=audios, 3..5=subtitles, 6=chapters.ffmeta
        assert!(
            joined.contains("-i /tmp/cc_de.vtt -f ffmetadata -i /tmp/chapters.ffmeta -map 0:v:0")
        );
        assert!(joined.contains("-map_metadata:g -1 -map_metadata:s -1 -map_chapters 6"));
        // Existing attachment is index 0; cover attachment is index 1.
        assert!(joined.contains("-attach /tmp/font.ttf -metadata:s:t:0 mimetype=application/x-truetype-font -metadata:s:t:0 filename=font.ttf"));
        assert!(joined.contains("-attach /tmp/poster.jpeg -metadata:s:t:1 mimetype=image/jpeg -metadata:s:t:1 filename=cover.jpg"));
        assert!(joined.contains("-attach /tmp/still.webp -metadata:s:t:2 mimetype=image/webp -metadata:s:t:2 filename=cover_land.webp"));
        // The air date is written as the date tag, without the time.
        assert!(joined.contains("-metadata:g date=2024-01-07 "));
    }

    #[test]
    fn extracts_ass_fonts_from_styles_and_inline_overrides() {
        let ass = concat!(
            "\u{feff}[Script Info]\n",
            "Title: Test\n",
            "\n",
            "[V4+ Styles]\n",
            "Format: Name, Fontname, Fontsize, PrimaryColour\n",
            "Style: Default,Trebuchet MS,20,&H00FFFFFF\n",
            "Style: Vertical,@MS Gothic,20,&H00FFFFFF\n",
            "Style: Dup,trebuchet ms,22,&H00FFFFFF\n",
            "\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,{\\fnOpen Sans}Hello {\\b1\\fn@Yu Mincho\\fs24}World\n",
            "Dialogue: 0,0:00:05.00,0:00:08.00,Default,,0,0,0,,{\\fn}Reset {\\fnMS GOTHIC}Dup {\\fnRoboto\\fnFira Sans}Two\n",
        );
        let fonts = extract_ass_fonts(ass.as_bytes());
        assert_eq!(
            fonts,
            vec![
                "Trebuchet MS",
                "MS Gothic",
                "Open Sans",
                "Yu Mincho",
                "Roboto",
                "Fira Sans",
            ]
        );
    }

    fn build_synthetic_sfnt(records: &[(u16, u16, u16, &[u8])]) -> Vec<u8> {
        let mut storage = Vec::new();
        let mut name_records = Vec::new();
        for &(platform_id, encoding_id, name_id, raw) in records {
            let offset = storage.len() as u16;
            let len = raw.len() as u16;
            storage.extend_from_slice(raw);
            name_records.extend_from_slice(&platform_id.to_be_bytes());
            name_records.extend_from_slice(&encoding_id.to_be_bytes());
            name_records.extend_from_slice(&0u16.to_be_bytes()); // languageID
            name_records.extend_from_slice(&name_id.to_be_bytes());
            name_records.extend_from_slice(&len.to_be_bytes());
            name_records.extend_from_slice(&offset.to_be_bytes());
        }
        let storage_offset = (6 + name_records.len()) as u16;
        let mut name_table = Vec::new();
        name_table.extend_from_slice(&0u16.to_be_bytes()); // format 0
        name_table.extend_from_slice(&(records.len() as u16).to_be_bytes());
        name_table.extend_from_slice(&storage_offset.to_be_bytes());
        name_table.extend_from_slice(&name_records);
        name_table.extend_from_slice(&storage);

        let table_offset: u32 = 12 + 16;
        let mut sfnt = Vec::new();
        sfnt.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]); // sfntVersion
        sfnt.extend_from_slice(&1u16.to_be_bytes()); // numTables
        sfnt.extend_from_slice(&[0u8; 6]); // searchRange, entrySelector, rangeShift
        sfnt.extend_from_slice(b"name");
        sfnt.extend_from_slice(&0u32.to_be_bytes()); // checksum
        sfnt.extend_from_slice(&table_offset.to_be_bytes());
        sfnt.extend_from_slice(&(name_table.len() as u32).to_be_bytes());
        sfnt.extend_from_slice(&name_table);
        sfnt
    }

    fn utf16be_bytes(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_be_bytes).collect()
    }

    #[test]
    fn discovers_sfnt_and_fallback_fonts_and_reports_missing() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("sub");
        std::fs::create_dir_all(&nested).unwrap();

        // Synthetic SFNT TTF with Windows UTF-16BE Family (1) and Typographic Family (16)
        // plus Mac Roman Full Name (4).
        let fam_utf16 = utf16be_bytes("CrdlSynth Family");
        let typo_utf16 = utf16be_bytes("CrdlSynth Typographic");
        let sfnt_bytes = build_synthetic_sfnt(&[
            (3, 1, 1, &fam_utf16),
            (3, 1, 16, &typo_utf16),
            (1, 0, 4, b"CrdlSynth MacFull"),
        ]);
        let sfnt_path = nested.join("opaque_name_123.ttf");
        std::fs::write(&sfnt_path, &sfnt_bytes).unwrap();

        let parsed = read_sfnt_font_names(&sfnt_path);
        assert!(parsed.iter().any(|n| n == "CrdlSynth Family"));
        assert!(parsed.iter().any(|n| n == "CrdlSynth Typographic"));
        assert!(parsed.iter().any(|n| n == "CrdlSynth MacFull"));

        // Synthetic TTC (TrueType Collection) with two faces.
        let ttc_face1 = utf16be_bytes("CrdlTtc Face One");
        let ttc_face2 = utf16be_bytes("CrdlTtc Face Two");
        let sfnt1 = build_synthetic_sfnt(&[(3, 1, 1, &ttc_face1)]);
        let sfnt2 = build_synthetic_sfnt(&[(3, 1, 1, &ttc_face2)]);
        let ttc_header_len: u32 = 12 + 2 * 4;
        let off1 = ttc_header_len;
        let off2 = off1 + sfnt1.len() as u32;
        let adjust_table_offset = |mut sfnt: Vec<u8>, base: u32| -> Vec<u8> {
            let old = u32::from_be_bytes([sfnt[20], sfnt[21], sfnt[22], sfnt[23]]);
            let new = old + base;
            sfnt[20..24].copy_from_slice(&new.to_be_bytes());
            sfnt
        };
        let mut ttc_bytes = Vec::new();
        ttc_bytes.extend_from_slice(b"ttcf");
        ttc_bytes.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
        ttc_bytes.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
        ttc_bytes.extend_from_slice(&2u32.to_be_bytes()); // numFonts
        ttc_bytes.extend_from_slice(&off1.to_be_bytes());
        ttc_bytes.extend_from_slice(&off2.to_be_bytes());
        ttc_bytes.extend_from_slice(&adjust_table_offset(sfnt1, off1));
        ttc_bytes.extend_from_slice(&adjust_table_offset(sfnt2, off2));
        let ttc_path = dir.path().join("collection.ttc");
        std::fs::write(&ttc_path, &ttc_bytes).unwrap();
        let ttc_parsed = read_sfnt_font_names(&ttc_path);
        assert!(ttc_parsed.iter().any(|n| n == "CrdlTtc Face One"));
        assert!(ttc_parsed.iter().any(|n| n == "CrdlTtc Face Two"));

        // Invalid SFNT file triggers filename stem fallback.
        let fallback_path = dir.path().join("Crdl_Fallback-Font.otf");
        std::fs::write(&fallback_path, b"not a real sfnt file").unwrap();

        let requested = vec![
            "crdlsynth family".to_string(),
            "CrdlTtc Face Two".to_string(),
            "Crdl Fallback Font".to_string(),
            "CrdlNonExistentFont999".to_string(),
        ];
        let (found, missing) = discover_font_files(&requested, &[dir.path().to_path_buf()]);
        assert_eq!(found.len(), 3, "found={found:?}");
        assert!(found.contains(&sfnt_path));
        assert!(found.contains(&ttc_path));
        assert!(found.contains(&fallback_path));
        assert_eq!(missing, vec!["CrdlNonExistentFont999"]);
    }

    #[test]
    fn parses_ffmpeg_duration() {
        let log = "Input #0, mov,mp4, from 'video.mp4':\n  Metadata:\n    encoder : x\n  \
                   Duration: 00:23:40.02, start: 0.000000, bitrate: 6163 kb/s\n";
        assert_eq!(parse_ffmpeg_duration(log), Some(1_420_020));
        assert_eq!(parse_ffmpeg_duration("  Duration: N/A, start: 0"), None);
        assert_eq!(parse_ffmpeg_duration("no such file"), None);
    }

    /// FFmpeg must not move a track by its (possibly misread) start time:
    /// audio stored at 3 s stays at 3 s relative to the picture.
    #[tokio::test]
    async fn keeps_audio_and_video_timestamps() {
        let (Some(ffmpeg), Some(ffprobe)) = (find_in_path("ffmpeg"), find_in_path("ffprobe"))
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("video.mp4");
        let audio = dir.path().join("audio.m4a");
        for (source, offset, path) in [
            ("color=c=black:s=160x90:d=6", "0", &video),
            ("sine=d=2", "3", &audio),
        ] {
            let status = Command::new(&ffmpeg)
                .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i"])
                .args([source, "-output_ts_offset", offset])
                .arg(path)
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        assert_eq!(media_duration_ms(&ffmpeg, &video).await, Some(6000));

        let output = dir.path().join("out.mkv");
        let mut req = sample_request();
        req.video = video;
        req.audios.truncate(1);
        req.audios[0].path = audio;
        req.subtitles.clear();
        req.attachments.clear();
        req.output = output.clone();
        req.ffmpeg = ffmpeg;
        mux_episode(&req).await.unwrap();

        let first_pts = |stream: &'static str| {
            let (ffprobe, output) = (ffprobe.clone(), output.clone());
            async move {
                let out = Command::new(ffprobe)
                    .args(["-v", "error", "-select_streams", stream])
                    .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
                    .arg(output)
                    .output()
                    .await
                    .unwrap();
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter_map(|l| l.trim_end_matches(',').parse::<f64>().ok())
                    .fold(f64::INFINITY, f64::min)
            }
        };
        let gap = first_pts("a:0").await - first_pts("v:0").await;
        assert!((gap - 3.0).abs() < 0.1, "audio starts {gap} s after video");
    }

    #[tokio::test]
    async fn muxes_mkv_with_chapters_and_cover_verified_by_ffprobe() {
        let Some(ffmpeg) = find_in_path("ffmpeg") else {
            return;
        };
        let Some(ffprobe) = find_in_path("ffprobe") else {
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("clear.mp4");
        let gen = Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x90:d=2",
                "-t",
                "2",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video)
            .status()
            .await
            .unwrap();
        assert!(gen.success(), "failed to generate synthetic test video");

        let cover = dir.path().join("thumb.jpg");
        let gen_cover = Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=16x16",
                "-frames:v",
                "1",
            ])
            .arg(&cover)
            .status()
            .await
            .unwrap();
        assert!(gen_cover.success(), "failed to generate synthetic cover");

        let output = dir.path().join("out.mkv");
        let req = MuxRequest {
            video,
            audios: Vec::new(),
            subtitles: Vec::new(),
            output: output.clone(),
            metadata: EpisodeMetadata {
                title: "Test Episode".into(),
                series_title: "Test Series".into(),
                season_number: 1,
                episode_number: 1.into(),
                ..EpisodeMetadata::default()
            },
            attachments: Vec::new(),
            track_name_lang: TrackNameLang::English,
            ffmpeg,
        };
        let extras = MuxExtras {
            chapters: vec![
                Chapter {
                    title: "Main".into(),
                    start_ms: 1_000,
                    end_ms: 2_000,
                },
                Chapter {
                    title: "Intro".into(),
                    start_ms: 0,
                    end_ms: 1_000,
                },
            ],
            cover: Some(cover),
            cover_land: None,
        };

        mux_episode_with_extras(&req, &extras).await.unwrap();
        assert!(output.is_file());

        // Verify temporary .ffmeta / .part files were cleaned up.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".ffmeta") || n.ends_with(".part"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        let probe = Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_chapters",
                "-show_streams",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success(), "ffprobe failed");

        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let chapters = json["chapters"].as_array().expect("chapters array");
        assert_eq!(chapters.len(), 2, "probe json: {json}");
        assert_eq!(chapters[0]["tags"]["title"], "Intro");
        assert_eq!(chapters[1]["tags"]["title"], "Main");

        let streams = json["streams"].as_array().expect("streams array");
        let cover_stream = streams
            .iter()
            .find(|s| s["codec_type"] == "attachment" || s["disposition"]["attached_pic"] == 1)
            .expect("cover attachment stream missing");
        assert_eq!(cover_stream["tags"]["filename"], "cover.jpg");
        assert_eq!(cover_stream["tags"]["mimetype"], "image/jpeg");
    }
}

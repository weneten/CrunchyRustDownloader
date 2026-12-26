//! Adds missing ASS subtitle fonts to an MKV that was already downloaded,
//! without downloading the episode again.
//!
//! 1. One FFmpeg pass extracts every ASS subtitle stream and dumps the fonts
//!    already attached to the file into a temporary folder.
//! 2. Fonts referenced by the subtitles but not covered by an attached font
//!    are resolved again (font folders, cache, system, Crunchyroll, Google).
//! 3. If new font files were found, the MKV is remuxed with stream copy
//!    (video/audio/subtitles untouched) plus the new attachments and replaces
//!    the original file atomically.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::Value;

use crate::{
    archive::resolve_ffprobe,
    config::Config,
    error::{CrdlError, Result},
    fontfaces::{
        extract_ass_font_faces, face_gaps, font_key, read_sfnt_faces, FaceRequest, GapKind,
        SfntFace,
    },
    fonts, mux,
};

/// Outcome of [`repair_fonts`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontRepairReport {
    /// File names of the fonts that were newly attached.
    pub added: Vec<String>,
    /// File names of embedded fonts that were swapped for a different local
    /// version (e.g. a newly uploaded, complete font file).
    pub replaced: Vec<String>,
    /// Font name typos corrected in the subtitles, as `"wrong" -> "right"`.
    pub corrected: Vec<String>,
    /// Fonts that are still not available as the original (see
    /// [`fonts::not_original`]).
    pub missing_fonts: Vec<String>,
}

/// Removes the temporary working folder when the repair ends or fails.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Streams of the MKV that matter for the font repair.
#[derive(Debug, Default, PartialEq, Eq)]
struct MkvStreams {
    /// Absolute stream indices of ASS/SSA subtitle streams.
    ass_streams: Vec<u64>,
    /// File names (lowercase) of attachments already in the file.
    attachment_names: HashSet<String>,
    /// Number of attachment streams (fonts, cover art, ...).
    attachment_count: usize,
    /// Absolute stream indices of the attachment streams.
    attachment_streams: Vec<u64>,
    /// Stored file name per attachment stream index.
    attachment_files: HashMap<u64, String>,
    /// Number of streams of all kinds.
    stream_count: u64,
    /// FFmpeg `-disposition` value per ASS stream index (`default+forced`, `0`).
    ass_dispositions: HashMap<u64, String>,
}

fn parse_streams(probe: &Value) -> MkvStreams {
    let mut out = MkvStreams::default();
    for stream in probe["streams"].as_array().into_iter().flatten() {
        out.stream_count += 1;
        let codec_type = stream["codec_type"].as_str().unwrap_or_default();
        let codec_name = stream["codec_name"].as_str().unwrap_or_default();
        match codec_type {
            "subtitle" if matches!(codec_name, "ass" | "ssa") => {
                if let Some(index) = stream["index"].as_u64() {
                    out.ass_streams.push(index);
                    let flags: Vec<&str> = stream["disposition"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter(|(_, v)| v.as_i64() == Some(1))
                        .map(|(k, _)| k.as_str())
                        .collect();
                    let value = if flags.is_empty() {
                        "0".to_string()
                    } else {
                        flags.join("+")
                    };
                    out.ass_dispositions.insert(index, value);
                }
            }
            "attachment" => {
                out.attachment_count += 1;
                if let Some(index) = stream["index"].as_u64() {
                    out.attachment_streams.push(index);
                }
                let filename = stream["tags"]
                    .as_object()
                    .and_then(|tags| {
                        tags.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("filename"))
                            .and_then(|(_, v)| v.as_str())
                    })
                    .unwrap_or_default();
                if !filename.is_empty() {
                    out.attachment_names.insert(filename.to_lowercase());
                    if let Some(index) = stream["index"].as_u64() {
                        out.attachment_files.insert(index, filename.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

async fn probe_streams(ffprobe: &Path, mkv: &Path) -> Result<MkvStreams> {
    let output = tokio::process::Command::new(ffprobe)
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(mkv)
        .output()
        .await
        .map_err(|e| CrdlError::Mux(format!("Could not start {}: {e}", ffprobe.display())))?;
    if !output.status.success() {
        return Err(CrdlError::Mux(format!(
            "ffprobe could not read {}: {}",
            mkv.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(parse_streams(&serde_json::from_slice(&output.stdout)?))
}

async fn run_ffmpeg(ffmpeg: &Path, cwd: Option<&Path>, args: &[OsString]) -> Result<()> {
    let mut cmd = tokio::process::Command::new(ffmpeg);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let output = cmd
        .args(args)
        .output()
        .await
        .map_err(|e| CrdlError::Mux(format!("Could not start {}: {e}", ffmpeg.display())))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: String = stderr
        .trim()
        .chars()
        .rev()
        .take(600)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Err(CrdlError::Mux(format!("FFmpeg failed: {tail}")))
}

/// Requested font names that no available face carries as family or full name.
fn uncovered_names(requested: &[String], available: &[SfntFace]) -> Vec<String> {
    let mut seen = HashSet::new();
    requested
        .iter()
        .filter(|name| {
            let key = font_key(name);
            !key.is_empty()
                && seen.insert(key.clone())
                && !available
                    .iter()
                    .any(|f| f.families.contains(&key) || f.full_names.contains(&key))
        })
        .cloned()
        .collect()
}

/// Fonts that are not available as the original: missing names and faces that
/// would render too bold. Sorted, without duplicates.
fn not_original(names: &[String], faces: &[FaceRequest], available: &[SfntFace]) -> Vec<String> {
    let mut out = uncovered_names(names, available);
    for gap in face_gaps(faces, available) {
        match gap.kind {
            GapKind::Missing => out.push(gap.request.family.clone()),
            GapKind::WrongWeight => out.push(gap.request.to_string()),
            GapKind::Synthesized => {}
        }
    }
    out.sort_by_key(|n| n.to_lowercase());
    out.dedup_by(|a, b| font_key(a) == font_key(b));
    out
}

/// A font attached to the MKV, dumped to a temporary file.
struct EmbeddedFont {
    index: u64,
    name: String,
    path: PathBuf,
    faces: Vec<SfntFace>,
}

/// The font files the user provides: configured attachments and every font in
/// the font folders (including the folders of uploaded attachments).
fn user_font_files(config: &Config) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = config
        .attachment_paths()
        .into_iter()
        .filter(|p| mux::is_supported_font_file(p) && p.is_file())
        .collect();
    let mut dirs = font_search_dirs(&config.font_dir_paths(), &config.attachment_paths());
    let cache = fonts::font_cache_dir();
    if !dirs.contains(&cache) {
        dirs.push(cache);
    }
    for file in mux::collect_font_files(&dirs) {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

fn same_face(a: &SfntFace, b: &SfntFace) -> bool {
    a.bold == b.bold && a.italic == b.italic && !a.families.is_disjoint(&b.families)
}

/// Embedded fonts for which a different local file exists: same file name, or
/// the same face (family, weight, italic) as a single-face embedded font.
/// Returns `(embedded stream index, embedded name, replacement file)`.
fn find_replacements(embedded: &[EmbeddedFont], local: &[PathBuf]) -> Vec<(u64, String, PathBuf)> {
    let local: Vec<(PathBuf, Vec<SfntFace>)> = local
        .iter()
        .map(|p| (p.clone(), read_sfnt_faces(p)))
        .filter(|(_, faces)| !faces.is_empty())
        .collect();
    let mut used: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    for font in embedded.iter().filter(|f| !f.faces.is_empty()) {
        let by_name = local.iter().find(|(p, _)| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(&font.name))
        });
        let candidate = by_name.or_else(|| {
            if font.faces.len() != 1 {
                return None;
            }
            local
                .iter()
                .find(|(_, faces)| faces.len() == 1 && same_face(&faces[0], &font.faces[0]))
        });
        let Some((path, _)) = candidate else { continue };
        if used.contains(path) {
            continue;
        }
        let (Ok(new), Ok(old)) = (std::fs::read(path), std::fs::read(&font.path)) else {
            continue;
        };
        if new == old {
            continue;
        }
        // Already embedded under another attachment? Then nothing to swap.
        if embedded
            .iter()
            .any(|e| std::fs::read(&e.path).is_ok_and(|b| b == new))
        {
            continue;
        }
        used.insert(path.clone());
        out.push((font.index, font.name.clone(), path.clone()));
    }
    out
}

/// Folders searched for fonts: configured font folders plus the folders of
/// manual attachments (Settings -> MKV Attachments uploads).
pub fn font_search_dirs(font_dirs: &[PathBuf], attachments: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = font_dirs.to_vec();
    for parent in attachments.iter().filter_map(|a| a.parent()) {
        if !parent.as_os_str().is_empty() && !dirs.iter().any(|d| d == parent) {
            dirs.push(parent.to_path_buf());
        }
    }
    dirs
}

/// Adds missing subtitle fonts to an existing MKV. See the module docs.
pub async fn repair_fonts(config: &Config, mkv: &Path) -> Result<FontRepairReport> {
    let mkv = std::fs::canonicalize(mkv)
        .map_err(|e| CrdlError::InvalidInput(format!("{}: {e}", mkv.display())))?;
    let ffmpeg = mux::resolve_ffmpeg(config)?;
    let ffprobe = resolve_ffprobe(&ffmpeg)?;

    let streams = probe_streams(&ffprobe, &mkv).await?;
    if streams.ass_streams.is_empty() {
        return Ok(FontRepairReport::default());
    }

    // 1. Extract subtitles and attached fonts in a single pass.
    let tmp = TempDir(std::env::temp_dir().join(format!("crdl-fontfix-{}", uuid::Uuid::new_v4())));
    tokio::fs::create_dir_all(&tmp.0).await?;
    // Each attachment gets its own safe name: FFmpeg refuses to dump under
    // the stored file name if it contains e.g. spaces ("Filename ... is unsafe").
    let mut args: Vec<OsString> = ["-v", "error", "-nostdin", "-y"]
        .iter()
        .map(OsString::from)
        .collect();
    for index in &streams.attachment_streams {
        args.push(format!("-dump_attachment:{index}").into());
        args.push(format!("crdl-att-{index}.bin").into());
    }
    args.push("-i".into());
    args.push(mkv.clone().into_os_string());
    for index in &streams.ass_streams {
        for part in ["-map", &format!("0:{index}"), "-c", "copy", "-f", "ass"] {
            args.push(part.into());
        }
        args.push(format!("crdl-sub-{index}.ass").into());
    }
    run_ffmpeg(&ffmpeg, Some(&tmp.0), &args).await?;

    let mut requested = Vec::new();
    let mut faces = Vec::new();
    let mut embedded_fonts: Vec<EmbeddedFont> = Vec::new();
    let mut entries = tokio::fs::read_dir(&tmp.0).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("crdl-sub-") && name.ends_with(".ass") {
            let bytes = tokio::fs::read(&path).await?;
            requested.extend(mux::extract_ass_fonts(&bytes));
            faces.extend(extract_ass_font_faces(&bytes));
        } else if let Some(index) = name
            .strip_prefix("crdl-att-")
            .and_then(|n| n.strip_suffix(".bin"))
            .and_then(|n| n.parse::<u64>().ok())
        {
            embedded_fonts.push(EmbeddedFont {
                index,
                name: streams
                    .attachment_files
                    .get(&index)
                    .cloned()
                    .unwrap_or_default(),
                faces: read_sfnt_faces(&path),
                path,
            });
        }
    }

    // Embedded fonts that have a different (e.g. newly uploaded) version.
    let local_files = user_font_files(config);
    let replacements = {
        let taken = std::mem::take(&mut embedded_fonts);
        let (embedded_back, replacements) = tokio::task::spawn_blocking(move || {
            let r = find_replacements(&taken, &local_files);
            (taken, r)
        })
        .await
        .map_err(|e| CrdlError::other(format!("font scan: {e}")))?;
        embedded_fonts = embedded_back;
        replacements
    };
    let replaced_indices: HashSet<u64> = replacements.iter().map(|(i, _, _)| *i).collect();
    let mut embedded: Vec<SfntFace> = embedded_fonts
        .iter()
        .filter(|f| !replaced_indices.contains(&f.index))
        .flat_map(|f| f.faces.iter().cloned())
        .collect();
    for (_, _, path) in &replacements {
        embedded.extend(read_sfnt_faces(path));
    }

    // 2. Resolve fonts and faces that the embedded fonts do not cover.
    let face_gaps_now = face_gaps(&faces, &embedded);
    let mut wanted = uncovered_names(&requested, &embedded);
    for gap in &face_gaps_now {
        if !wanted
            .iter()
            .any(|n| font_key(n) == font_key(&gap.request.family))
        {
            wanted.push(gap.request.family.clone());
        }
    }
    if wanted.is_empty() && replacements.is_empty() {
        return Ok(FontRepairReport::default());
    }
    let wanted_faces: Vec<FaceRequest> = faces
        .iter()
        .filter(|f| wanted.iter().any(|n| font_key(n) == font_key(&f.family)))
        .cloned()
        .collect();
    let attached = if wanted.is_empty() {
        Vec::new()
    } else {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| CrdlError::other(format!("HTTP client: {e}")))?;
        let search_dirs = font_search_dirs(&config.font_dir_paths(), &config.attachment_paths());
        fonts::resolve_ass_fonts(
            &http,
            &config.api_base_url,
            &wanted,
            &wanted_faces,
            &search_dirs,
            &fonts::font_cache_dir(),
        )
        .await
        .attached
    };

    // Fonts only count as new if no attachment of that name exists already
    // (e.g. a look-alike attached during the download).
    let mut seen_names = streams.attachment_names.clone();
    for (_, _, path) in &replacements {
        if let Some(n) = path.file_name() {
            seen_names.insert(n.to_string_lossy().to_lowercase());
        }
    }
    let new_files: Vec<PathBuf> = attached
        .into_iter()
        .filter(|path| {
            path.file_name()
                .map(|n| seen_names.insert(n.to_string_lossy().to_lowercase()))
                .unwrap_or(false)
        })
        .collect();

    // What is still not original once the new files are in the MKV.
    let mut available = embedded;
    for file in &new_files {
        available.extend(read_sfnt_faces(file));
    }
    let mut missing_fonts = not_original(&requested, &faces, &available);

    // Names one typo away from an available font ("Trebuchet MS Bo9ld") are
    // corrected in the subtitle tracks, which are then swapped in the remux.
    let fixes = crate::fonttypos::typo_fixes(
        &uncovered_names(&requested, &available),
        &crate::fonttypos::display_names(&available),
    );
    let mut fixed_subs: Vec<(u64, PathBuf)> = Vec::new();
    for index in streams.ass_streams.iter().filter(|_| !fixes.is_empty()) {
        let source = tmp.0.join(format!("crdl-sub-{index}.ass"));
        let Ok(bytes) = tokio::fs::read(&source).await else {
            continue;
        };
        if let Some(new) = crate::fonttypos::rewrite_ass_fonts(&bytes, &fixes) {
            let fixed = tmp.0.join(format!("crdl-fixed-{index}.ass"));
            tokio::fs::write(&fixed, new).await?;
            fixed_subs.push((*index, fixed));
        }
    }
    let corrected: Vec<String> = if fixed_subs.is_empty() {
        Vec::new()
    } else {
        let rename = |name: &str| -> String {
            fixes
                .iter()
                .find(|(from, _)| font_key(from) == font_key(name))
                .map_or_else(|| name.to_string(), |(_, to)| to.clone())
        };
        let requested: Vec<String> = requested.iter().map(|n| rename(n)).collect();
        let faces: Vec<FaceRequest> = faces
            .iter()
            .map(|f| FaceRequest {
                family: rename(&f.family),
                ..f.clone()
            })
            .collect();
        missing_fonts = not_original(&requested, &faces, &available);
        fixes
            .iter()
            .map(|(from, to)| format!("\"{from}\" -> \"{to}\""))
            .collect()
    };

    if new_files.is_empty() && replacements.is_empty() && fixed_subs.is_empty() {
        return Ok(FontRepairReport {
            missing_fonts,
            ..Default::default()
        });
    }

    // 3. Remux with stream copy plus the new fonts, then replace the file.
    let parent = mkv.parent().unwrap_or(Path::new("."));
    let out = parent.join(format!(".crdl-fontfix-{}.mkv", uuid::Uuid::new_v4()));
    let cleanup = TempFile(out.clone());
    let mut args: Vec<OsString> = ["-v", "error", "-nostdin", "-y", "-i"]
        .iter()
        .map(OsString::from)
        .collect();
    args.push(mkv.clone().into_os_string());
    if fixed_subs.is_empty() {
        for part in ["-map", "0"] {
            args.push(part.into());
        }
        for (index, _, _) in &replacements {
            args.push("-map".into());
            args.push(format!("-0:{index}").into());
        }
    } else {
        // Every stream in its old place, the corrected subtitle tracks taken
        // from their own inputs. Naming one stream's metadata source turns off
        // FFmpeg's automatic copy for all streams, so each one is named.
        for (_, path) in &fixed_subs {
            args.push("-i".into());
            args.push(path.clone().into_os_string());
        }
        let mut out = 0usize;
        for index in 0..streams.stream_count {
            if replacements.iter().any(|(i, _, _)| *i == index) {
                continue;
            }
            match fixed_subs.iter().position(|(i, _)| *i == index) {
                Some(input) => {
                    args.push("-map".into());
                    args.push(format!("{}:0", input + 1).into());
                    let disposition = streams
                        .ass_dispositions
                        .get(&index)
                        .cloned()
                        .unwrap_or_else(|| "0".into());
                    args.push(format!("-disposition:{out}").into());
                    args.push(disposition.into());
                }
                None => {
                    args.push("-map".into());
                    args.push(format!("0:{index}").into());
                }
            }
            args.push(format!("-map_metadata:s:{out}").into());
            args.push(format!("0:s:{index}").into());
            out += 1;
        }
    }
    for part in ["-c", "copy"] {
        args.push(part.into());
    }
    let base = streams.attachment_count - replacements.len();
    let mut replaced = Vec::new();
    let files: Vec<&PathBuf> = replacements
        .iter()
        .map(|(_, name, path)| {
            replaced.push(name.clone());
            path
        })
        .chain(new_files.iter())
        .collect();
    let mut added = Vec::new();
    for (i, font) in files.iter().enumerate() {
        let font: &PathBuf = font;
        let idx = base + i;
        let name = font
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("font-{i}.ttf"));
        args.push("-attach".into());
        args.push(font.clone().into_os_string());
        args.push(format!("-metadata:s:t:{idx}").into());
        args.push(format!("mimetype={}", mux::attachment_mimetype(font)).into());
        args.push(format!("-metadata:s:t:{idx}").into());
        args.push(format!("filename={name}").into());
        if i >= replacements.len() {
            added.push(name);
        }
    }
    for part in ["-max_muxing_queue_size", "4096", "-f", "matroska"] {
        args.push(part.into());
    }
    args.push(out.clone().into_os_string());
    run_ffmpeg(&ffmpeg, None, &args).await?;

    let new_len = tokio::fs::metadata(&out)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let old_len = tokio::fs::metadata(&mkv)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if new_len < old_len / 2 {
        return Err(CrdlError::Mux(format!(
            "Remuxed file is unexpectedly small ({new_len} of {old_len} bytes); original kept."
        )));
    }
    tokio::fs::rename(&out, &mkv)
        .await
        .map_err(|e| CrdlError::Mux(format!("Could not replace {}: {e}", mkv.display())))?;
    std::mem::forget(cleanup);

    Ok(FontRepairReport {
        added,
        replaced,
        corrected,
        missing_fonts,
    })
}

/// Removes the temporary remux output unless it replaced the original.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ffprobe_attachments(mkv: &Path) -> Vec<String> {
        let out = tokio::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(mkv)
            .output()
            .await
            .expect("ffprobe must be installed");
        let probe: Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut names: Vec<String> = parse_streams(&probe).attachment_names.into_iter().collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn adds_missing_fonts_to_existing_mkv_without_redownload() {
        let dir = tempfile::tempdir().unwrap();
        let fonts_dir = dir.path().join("fonts");
        std::fs::create_dir_all(&fonts_dir).unwrap();
        std::fs::write(
            fonts_dir.join("Crdl Test Font_0.ttf"),
            crate::fonts::tests::synthetic_ttf("CrdlTestFont"),
        )
        .unwrap();

        let ass = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,CrdlTestFont,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\fnCrdlNowhereFont}Hello\n";
        let ass_path = dir.path().join("sub.ass");
        std::fs::write(&ass_path, ass).unwrap();
        let mkv = dir.path().join("episode.mkv");
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:d=1",
                "-i",
            ])
            .arg(&ass_path)
            .args(["-map", "0", "-map", "1", "-c:v", "ffv1", "-c:s", "copy"])
            .arg(&mkv)
            .status()
            .await
            .expect("ffmpeg must be installed");
        assert!(status.success());
        assert!(ffprobe_attachments(&mkv).await.is_empty());

        let config = Config {
            font_dirs: vec![fonts_dir.display().to_string()],
            // Not production: no Crunchyroll/Google requests.
            api_base_url: "http://127.0.0.1:9".into(),
            ..Config::default()
        };

        let report = repair_fonts(&config, &mkv).await.unwrap();
        assert_eq!(report.added, vec!["Crdl Test Font_0.ttf".to_string()]);
        assert_eq!(report.missing_fonts, vec!["CrdlNowhereFont".to_string()]);
        assert_eq!(
            ffprobe_attachments(&mkv).await,
            vec!["crdl test font_0.ttf".to_string()]
        );

        // Video and subtitle stream are still there, no temp files left.
        let out = tokio::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&mkv)
            .output()
            .await
            .unwrap();
        let probe: Value = serde_json::from_slice(&out.stdout).unwrap();
        let types: Vec<&str> = probe["streams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["codec_type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["video", "subtitle", "attachment"]);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".crdl-fontfix-")
            })
            .collect();
        assert!(leftovers.is_empty());

        // A second run finds nothing new and leaves the file alone.
        let again = repair_fonts(&config, &mkv).await.unwrap();
        assert!(again.added.is_empty());
        assert_eq!(again.missing_fonts, vec!["CrdlNowhereFont".to_string()]);
    }

    #[tokio::test]
    async fn retry_corrects_font_name_typos_and_keeps_track_order() {
        use crate::fontfaces::tests::synthetic_face_font;
        let dir = tempfile::tempdir().unwrap();
        let fonts_dir = dir.path().join("fonts");
        std::fs::create_dir_all(&fonts_dir).unwrap();
        std::fs::write(
            fonts_dir.join("CrdlTypo-Bold.ttf"),
            synthetic_face_font("Crdl Typo Sans", "Crdl Typo Sans Bold", 700, 1 << 5),
        )
        .unwrap();
        let header = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n";
        let events = "\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:00.00,0:00:01.00,Sign,,0,0,0,,Hello\n";
        let typo = format!("{header}Style: Sign,Crdl Typo Sans Bo9ld,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n{events}");
        let fine = format!("{header}Style: Sign,Crdl Typo Sans Bold,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n{events}");
        let (typo_path, fine_path) = (dir.path().join("typo.ass"), dir.path().join("fine.ass"));
        std::fs::write(&typo_path, typo).unwrap();
        std::fs::write(&fine_path, fine).unwrap();
        let mkv = dir.path().join("episode.mkv");
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:d=1",
                "-i",
            ])
            .arg(&typo_path)
            .arg("-i")
            .arg(&fine_path)
            .args([
                "-map", "0", "-map", "1", "-map", "2", "-c:v", "ffv1", "-c:s", "copy",
            ])
            .args([
                "-metadata:s:s:0",
                "language=ger",
                "-metadata:s:s:0",
                "title=Deutsch [Signs]",
            ])
            .args([
                "-disposition:s:0",
                "forced",
                "-metadata:s:s:1",
                "language=eng",
            ])
            .args(["-disposition:s:1", "default"])
            .arg(&mkv)
            .status()
            .await
            .expect("ffmpeg must be installed");
        assert!(status.success());

        let config = Config {
            font_dirs: vec![fonts_dir.display().to_string()],
            api_base_url: "http://127.0.0.1:9".into(),
            ..Config::default()
        };
        let report = repair_fonts(&config, &mkv).await.unwrap();
        assert_eq!(report.added, vec!["CrdlTypo-Bold.ttf".to_string()]);
        assert_eq!(
            report.corrected,
            vec!["\"Crdl Typo Sans Bo9ld\" -> \"Crdl Typo Sans Bold\"".to_string()]
        );
        assert!(
            report.missing_fonts.is_empty(),
            "{:?}",
            report.missing_fonts
        );

        // Same streams in the same order, with language, title and flags kept.
        let out = tokio::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&mkv)
            .output()
            .await
            .unwrap();
        let probe: Value = serde_json::from_slice(&out.stdout).unwrap();
        let streams = probe["streams"].as_array().unwrap();
        let types: Vec<&str> = streams
            .iter()
            .map(|s| s["codec_type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["video", "subtitle", "subtitle", "attachment"]);
        assert_eq!(streams[1]["tags"]["language"], "ger");
        assert_eq!(streams[1]["tags"]["title"], "Deutsch [Signs]");
        assert_eq!(streams[1]["disposition"]["forced"], 1);
        assert_eq!(streams[2]["tags"]["language"], "eng");
        assert_eq!(streams[2]["disposition"]["default"], 1);

        // The subtitle names the real font now.
        let sub = dir.path().join("check.ass");
        let status = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&mkv)
            .args(["-map", "0:s:0", "-c", "copy"])
            .arg(&sub)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let text = std::fs::read_to_string(&sub).unwrap();
        assert!(text.contains("Style: Sign,Crdl Typo Sans Bold,"), "{text}");

        // Nothing left to do on a second run.
        let again = repair_fonts(&config, &mkv).await.unwrap();
        assert!(again.corrected.is_empty() && again.added.is_empty());
    }

    #[tokio::test]
    async fn retry_adds_the_regular_face_when_only_bold_is_embedded() {
        use crate::fontfaces::tests::synthetic_face_font;
        let dir = tempfile::tempdir().unwrap();
        let bold = dir.path().join("AdobeArabic-Bold.otf");
        std::fs::write(
            &bold,
            synthetic_face_font("Adobe Arabic", "Adobe Arabic Bold", 700, 1 << 5),
        )
        .unwrap();
        let ass = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,adobe arabic,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,regular {\\b1}bold\n";
        let ass_path = dir.path().join("sub.ass");
        std::fs::write(&ass_path, ass).unwrap();
        let mkv = dir.path().join("episode.mkv");
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:d=1",
                "-i",
            ])
            .arg(&ass_path)
            .args([
                "-map", "0", "-map", "1", "-c:v", "ffv1", "-c:s", "copy", "-attach",
            ])
            .arg(&bold)
            .args([
                "-metadata:s:t:0",
                "mimetype=application/vnd.ms-opentype",
                "-metadata:s:t:0",
                "filename=AdobeArabic-Bold.otf",
            ])
            .arg(&mkv)
            .status()
            .await
            .expect("ffmpeg must be installed");
        assert!(status.success());

        let empty_fonts = dir.path().join("empty");
        std::fs::create_dir_all(&empty_fonts).unwrap();
        let mut config = Config {
            font_dirs: vec![empty_fonts.display().to_string()],
            api_base_url: "http://127.0.0.1:9".into(),
            ..Config::default()
        };

        // Only Bold available anywhere: reported as too bold, file untouched.
        let report = repair_fonts(&config, &mkv).await.unwrap();
        assert!(report.added.is_empty());
        assert_eq!(
            report.missing_fonts,
            vec!["adobe arabic (Regular)".to_string()]
        );

        // The Regular face shows up in the font folder: retry adds it.
        let fonts_dir = dir.path().join("fonts");
        std::fs::create_dir_all(&fonts_dir).unwrap();
        std::fs::write(
            fonts_dir.join("AdobeArabic-Regular.otf"),
            synthetic_face_font("Adobe Arabic", "Adobe Arabic", 400, 1 << 6),
        )
        .unwrap();
        config.font_dirs = vec![fonts_dir.display().to_string()];
        let report = repair_fonts(&config, &mkv).await.unwrap();
        assert_eq!(report.added, vec!["AdobeArabic-Regular.otf".to_string()]);
        assert!(
            report.missing_fonts.is_empty(),
            "{:?}",
            report.missing_fonts
        );
        assert_eq!(
            ffprobe_attachments(&mkv).await,
            vec![
                "adobearabic-bold.otf".to_string(),
                "adobearabic-regular.otf".to_string()
            ]
        );
        // A new version of the embedded Bold file shows up (same file name,
        // different content, e.g. the complete desktop font): it is swapped.
        let new_bold = synthetic_face_font("Adobe Arabic", "Adobe Arabic Bold v2", 700, 1 << 5);
        std::fs::write(fonts_dir.join("AdobeArabic-Bold.otf"), &new_bold).unwrap();
        let report = repair_fonts(&config, &mkv).await.unwrap();
        assert!(report.added.is_empty());
        assert_eq!(report.replaced, vec!["AdobeArabic-Bold.otf".to_string()]);
        assert!(report.missing_fonts.is_empty());
        assert_eq!(
            ffprobe_attachments(&mkv).await,
            vec![
                "adobearabic-bold.otf".to_string(),
                "adobearabic-regular.otf".to_string()
            ],
            "no duplicate attachment"
        );
        let dump = dir.path().join("dump");
        std::fs::create_dir_all(&dump).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .current_dir(&dump)
            .args([
                "-v",
                "error",
                "-y",
                "-dump_attachment:m:filename:AdobeArabic-Bold.otf",
                "b.otf",
                "-i",
            ])
            .arg(&mkv)
            .args(["-f", "null", "-"])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(dump.join("b.otf")).unwrap(), new_bold);

        // Running again changes nothing.
        let report = repair_fonts(&config, &mkv).await.unwrap();
        assert!(report.added.is_empty() && report.replaced.is_empty());
    }

    #[test]
    fn parses_ass_streams_and_attachments() {
        let probe = serde_json::json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264"},
                {"index": 1, "codec_type": "audio", "codec_name": "aac"},
                {"index": 2, "codec_type": "subtitle", "codec_name": "ass"},
                {"index": 3, "codec_type": "subtitle", "codec_name": "subrip"},
                {"index": 4, "codec_type": "subtitle", "codec_name": "ssa"},
                {"index": 5, "codec_type": "attachment", "tags": {"filename": "Arial.ttf"}},
                {"index": 6, "codec_type": "attachment", "tags": {"FILENAME": "cover.jpg"}},
            ]
        });
        let streams = parse_streams(&probe);
        assert_eq!(streams.ass_streams, vec![2, 4]);
        assert_eq!(streams.attachment_count, 2);
        assert_eq!(streams.attachment_streams, vec![5, 6]);
        assert!(streams.attachment_names.contains("arial.ttf"));
        assert!(streams.attachment_names.contains("cover.jpg"));
    }

    #[test]
    fn reports_missing_names_and_too_bold_faces() {
        let face = |family: &str, full: &str, bold: bool| SfntFace {
            families: [font_key(family)].into_iter().collect(),
            full_names: [font_key(full)].into_iter().collect(),
            bold,
            italic: false,
            ..Default::default()
        };
        let available = [
            face("Arial", "Arial", false),
            face("Arial", "Arial Bold", true),
            face("Adobe Arabic", "Adobe Arabic Bold", true),
        ];
        let names: Vec<String> = ["Arial", "Arial Bold", "Adobe Arabic", "Arial Unicode MS"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let faces = vec![
            FaceRequest::regular("Arial"),
            FaceRequest::regular("adobe arabic"),
            FaceRequest {
                family: "Arial".into(),
                bold: true,
                italic: true,
            },
        ];
        assert_eq!(
            not_original(&names, &faces, &available),
            vec!["adobe arabic (Regular)", "Arial Unicode MS"]
        );
        assert_eq!(
            uncovered_names(&names, &available),
            vec!["Arial Unicode MS".to_string()]
        );
    }

    #[test]
    fn search_dirs_include_attachment_folders_once() {
        let dirs = font_search_dirs(
            &[PathBuf::from("/fonts")],
            &[
                PathBuf::from("/config/uploads/a.ttf"),
                PathBuf::from("/config/uploads/b.otf"),
                PathBuf::from("/fonts/c.ttf"),
            ],
        );
        assert_eq!(
            dirs,
            vec![PathBuf::from("/fonts"), PathBuf::from("/config/uploads")]
        );
    }
}

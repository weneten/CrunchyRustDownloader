//! Record of downloaded episodes, stored as `.crdl-rs-archive.json` in the
//! output directory. Episodes are identified by their Crunchyroll IDs, so they
//! are still recognized after a change of template, title language or folder.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    error::{CrdlError, Result},
    util::find_in_path,
};

pub const ARCHIVE_FILE: &str = ".crdl-rs-archive.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchiveEntry {
    /// Episode ID plus the IDs of all dub versions.
    pub ids: Vec<String>,
    /// Relative to the output directory where possible.
    pub path: PathBuf,
    /// Empty if the tracks of the file are unknown.
    pub audio: Vec<String>,
    pub subtitles: Vec<String>,
    pub cc: Vec<String>,
    /// ASS subtitle fonts that are not embedded as the original font (missing
    /// entirely or replaced by a look-alike). Empty if all are present or the
    /// state is unknown.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_fonts: Vec<String>,
    /// Audio languages that are not in this file because their version of the
    /// episode is cut differently.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_cuts: Vec<String>,
    /// The file is such a differently cut version. It does not count as the
    /// episode itself.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_other_cut: bool,
}

impl ArchiveEntry {
    fn matches(&self, ids: &[String]) -> bool {
        self.ids.iter().any(|id| ids.contains(id))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ArchiveData {
    #[serde(default)]
    episodes: Vec<ArchiveEntry>,
}

/// Every change rewrites the whole file, and several episodes can finish at the
/// same time.
fn write_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone)]
pub struct Archive {
    root: PathBuf,
}

impl Archive {
    pub fn new(output_dir: &Path) -> Self {
        Self {
            root: output_dir.to_path_buf(),
        }
    }

    fn file(&self) -> PathBuf {
        self.root.join(ARCHIVE_FILE)
    }

    fn load(&self) -> Result<ArchiveData> {
        let file = self.file();
        let error = |e: String| CrdlError::Message(format!("Archive {}: {e}", file.display()));
        match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| error(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ArchiveData::default()),
            Err(e) => Err(error(e.to_string())),
        }
    }

    fn stored_path(&self, path: &Path) -> PathBuf {
        let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let path = canonical(path);
        match path.strip_prefix(canonical(&self.root)) {
            Ok(relative) => relative.to_path_buf(),
            Err(_) => path,
        }
    }

    pub fn resolve(&self, entry: &ArchiveEntry) -> PathBuf {
        self.root.join(&entry.path)
    }

    /// Entry of an episode whose file still exists.
    pub fn find(&self, ids: &[String]) -> Result<Option<ArchiveEntry>> {
        Ok(self
            .load()?
            .episodes
            .into_iter()
            .find(|e| !e.is_other_cut && e.matches(ids) && is_non_empty_file(&self.resolve(e))))
    }

    /// IDs of all episodes whose files still exist.
    pub fn existing_ids(&self) -> Result<HashSet<String>> {
        Ok(self
            .load()?
            .episodes
            .into_iter()
            .filter(|e| !e.is_other_cut && is_non_empty_file(&self.resolve(e)))
            .flat_map(|e| e.ids)
            .collect())
    }

    /// Whether the existing file at `path` belongs to a different episode.
    pub fn is_taken_by_other(&self, path: &Path, ids: &[String]) -> Result<bool> {
        if !path.is_file() {
            return Ok(false);
        }
        let stored = self.stored_path(path);
        Ok(self
            .load()?
            .episodes
            .iter()
            .any(|e| e.path == stored && !e.matches(ids)))
    }

    fn save(&self, data: &ArchiveData) -> Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let file = self.file();
        let tmp = self
            .root
            .join(format!("{ARCHIVE_FILE}.tmp.{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(data)?)?;
        std::fs::rename(&tmp, &file).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        Ok(())
    }

    /// Lists all recorded archive entries paired with whether their file still
    /// exists and is non-empty on disk.
    pub fn list(&self) -> Result<Vec<(ArchiveEntry, bool)>> {
        Ok(self
            .load()?
            .episodes
            .into_iter()
            .map(|entry| {
                let exists = is_non_empty_file(&self.resolve(&entry));
                (entry, exists)
            })
            .collect())
    }

    /// Removes entries whose files no longer exist on disk and saves atomically
    /// if any entries were pruned. Returns the number of removed entries.
    pub fn remove_missing(&self) -> Result<usize> {
        let _lock = write_lock();
        let mut data = self.load()?;
        let before = data.episodes.len();
        data.episodes
            .retain(|entry| is_non_empty_file(&self.resolve(entry)));
        let removed = before - data.episodes.len();
        if removed > 0 {
            self.save(&data)?;
        }
        Ok(removed)
    }

    /// Removes the entry of the file `path` or else the episode with any ID in
    /// `ids`, saving atomically when a match was removed.
    pub fn remove_entry(
        &self,
        path: Option<&Path>,
        ids: &[String],
    ) -> Result<Option<ArchiveEntry>> {
        let _lock = write_lock();
        let mut data = self.load()?;
        let stored_path = path.map(|p| self.stored_path(p));
        let by_path = data.episodes.iter().position(|e| {
            stored_path.as_ref().is_some_and(|sp| e.path == *sp)
                || path.is_some_and(|p| e.path == p || self.resolve(e) == p)
        });
        let pos = by_path.or_else(|| {
            data.episodes
                .iter()
                .position(|e| !e.is_other_cut && e.matches(ids))
        });
        let Some(idx) = pos else {
            return Ok(None);
        };
        let removed = data.episodes.remove(idx);
        self.save(&data)?;
        Ok(Some(removed))
    }

    /// Updates the missing-font list of the entry for `path` in place.
    /// Returns `false` if no entry belongs to that file.
    pub fn set_missing_fonts(&self, path: &Path, missing_fonts: Vec<String>) -> Result<bool> {
        let _lock = write_lock();
        let mut data = self.load()?;
        let stored = self.stored_path(path);
        let Some(entry) = data.episodes.iter_mut().find(|e| e.path == stored) else {
            return Ok(false);
        };
        entry.missing_fonts = missing_fonts;
        self.save(&data)?;
        Ok(true)
    }

    /// Adds or replaces the entry of an episode. `entry.path` is the real path
    /// of the existing file.
    pub fn record(&self, mut entry: ArchiveEntry) -> Result<()> {
        let _lock = write_lock();
        let mut data = self.load()?;
        entry.path = self.stored_path(&entry.path);
        // A differently cut version shares an ID with its episode.
        data.episodes.retain(|e| {
            e.path != entry.path && !(e.is_other_cut == entry.is_other_cut && e.matches(&entry.ids))
        });
        data.episodes.push(entry);
        self.save(&data)
    }
}

pub fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Collects all MKV files below `dir`, ignoring hidden directories and symlinks.
pub fn find_mkv_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(e) if current == dir => {
                return Err(CrdlError::InvalidInput(format!(
                    "Could not read directory {}: {e}",
                    dir.display()
                )))
            }
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Locates `ffprobe` next to the given FFmpeg or in `PATH`.
pub fn resolve_ffprobe(ffmpeg: &Path) -> Result<PathBuf> {
    let sibling = ffmpeg.with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    if sibling.is_file() {
        return Ok(sibling);
    }
    find_in_path("ffprobe").ok_or_else(|| {
        CrdlError::Mux("ffprobe was not found. It is part of the FFmpeg package.".into())
    })
}

/// Reads the archive entry from the tags of an MKV created by crdl. Returns
/// `None` for files without an episode ID.
pub async fn probe_mkv(ffprobe: &Path, path: &Path) -> Result<Option<ArchiveEntry>> {
    let output = tokio::process::Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .await
        .map_err(|e| CrdlError::Mux(format!("Could not start {}: {e}", ffprobe.display())))?;
    if !output.status.success() {
        return Err(CrdlError::Mux(format!(
            "ffprobe could not read {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(entry_from_probe(
        &serde_json::from_slice(&output.stdout)?,
        path,
    ))
}

fn entry_from_probe(probe: &Value, path: &Path) -> Option<ArchiveEntry> {
    let id = tag(&probe["format"], "EPISODE_ID")?;
    let mut entry = ArchiveEntry {
        ids: vec![id.to_string()],
        path: path.to_path_buf(),
        is_other_cut: tag(&probe["format"], "CUT").is_some(),
        ..Default::default()
    };
    for stream in probe["streams"].as_array().into_iter().flatten() {
        let Some(title) = tag(stream, "title") else {
            continue;
        };
        let is_cc = title.ends_with("[CC]");
        let title = title
            .trim_end_matches("[CC]")
            .trim()
            .trim_end_matches("[Signs & Songs]")
            .trim()
            .trim_end_matches("[Forced]")
            .trim();
        // Track titles are "Name (locale)" or just the locale.
        let locale = title
            .strip_suffix(')')
            .and_then(|t| t.rsplit_once('('))
            .map_or(title, |(_, locale)| locale)
            .to_string();
        let push_unique = |list: &mut Vec<String>, loc: String| {
            if !list.iter().any(|l| l.eq_ignore_ascii_case(&loc)) {
                list.push(loc);
            }
        };
        match stream["codec_type"].as_str() {
            Some("audio") => push_unique(&mut entry.audio, locale),
            Some("subtitle") if is_cc => push_unique(&mut entry.cc, locale),
            Some("subtitle") => push_unique(&mut entry.subtitles, locale),
            _ => {}
        }
    }
    Some(entry)
}

fn tag<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value["tags"]
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn finds_episode_by_any_id_while_the_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::new(dir.path());
        let file = dir.path().join("a.mkv");
        std::fs::write(&file, b"x").unwrap();
        archive
            .record(ArchiveEntry {
                ids: ids(&["G1", "G1_DE"]),
                path: file.clone(),
                ..Default::default()
            })
            .unwrap();

        let entry = archive.find(&ids(&["G1_DE"])).unwrap().unwrap();
        assert_eq!(entry.path, PathBuf::from("a.mkv"));
        assert!(archive.find(&ids(&["G2"])).unwrap().is_none());
        assert!(archive.is_taken_by_other(&file, &ids(&["G2"])).unwrap());
        assert!(!archive.is_taken_by_other(&file, &ids(&["G1"])).unwrap());

        std::fs::remove_file(&file).unwrap();
        assert!(archive.find(&ids(&["G1"])).unwrap().is_none());
    }

    #[test]
    fn a_differently_cut_version_does_not_count_as_the_episode() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::new(dir.path());
        let (main, other) = (dir.path().join("a.mkv"), dir.path().join("a [ko-KR].mkv"));
        std::fs::write(&main, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        let other_entry = ArchiveEntry {
            ids: ids(&["G1_KO"]),
            path: other.clone(),
            is_other_cut: true,
            ..Default::default()
        };
        let main_entry = ArchiveEntry {
            ids: ids(&["G1", "G1_KO"]),
            path: main.clone(),
            other_cuts: ids(&["ko-KR"]),
            ..Default::default()
        };
        // Neither replaces the other, whichever is recorded first or again.
        archive.record(other_entry.clone()).unwrap();
        archive.record(main_entry.clone()).unwrap();
        archive.record(other_entry).unwrap();
        archive.record(main_entry.clone()).unwrap();
        assert_eq!(archive.list().unwrap().len(), 2);
        let found = archive.find(&ids(&["G1_KO"])).unwrap().unwrap();
        assert_eq!(found.path, PathBuf::from("a.mkv"));

        // By ID the episode is removed, by path exactly that file.
        let removed = archive.remove_entry(None, &ids(&["G1_KO"])).unwrap();
        assert_eq!(removed.unwrap().path, PathBuf::from("a.mkv"));
        archive.record(main_entry).unwrap();
        let removed = archive
            .remove_entry(Some(&other), &ids(&["G1_KO"]))
            .unwrap();
        assert!(removed.unwrap().is_other_cut);

        // Without the episode itself, the other version is not enough.
        std::fs::remove_file(&main).unwrap();
        assert!(archive.find(&ids(&["G1"])).unwrap().is_none());
        assert!(archive.existing_ids().unwrap().is_empty());
    }

    #[test]
    fn broken_archive_is_reported_and_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::new(dir.path());
        std::fs::write(dir.path().join(ARCHIVE_FILE), b"not json").unwrap();
        assert!(archive.find(&ids(&["G1"])).is_err());
        assert!(archive.record(ArchiveEntry::default()).is_err());
        assert_eq!(
            std::fs::read(dir.path().join(ARCHIVE_FILE)).unwrap(),
            b"not json"
        );
    }

    #[test]
    fn reads_id_and_locales_from_probe() {
        let probe = serde_json::json!({
            "format": {"tags": {"EPISODE_ID": "G1"}},
            "streams": [
                {"codec_type": "video"},
                {"codec_type": "audio", "tags": {"title": "Deutsch (de-DE)"}},
                {"codec_type": "subtitle", "tags": {"title": "xx-YY"}},
                {"codec_type": "subtitle", "tags": {"title": "English (en-US) [CC]"}}
            ]
        });
        let entry = entry_from_probe(&probe, Path::new("a.mkv")).unwrap();
        assert_eq!(entry.ids, ids(&["G1"]));
        assert_eq!(entry.audio, ids(&["de-DE"]));
        assert_eq!(entry.subtitles, ids(&["xx-YY"]));
        assert_eq!(entry.cc, ids(&["en-US"]));
        let foreign = serde_json::json!({"format": {"tags": {"title": "Movie"}}});
        assert!(entry_from_probe(&foreign, Path::new("b.mkv")).is_none());
    }

    #[test]
    fn list_reports_presence_and_remove_missing_prunes_stale_entries() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::new(dir.path());

        assert!(archive.list().unwrap().is_empty());
        assert_eq!(archive.remove_missing().unwrap(), 0);
        assert!(!dir.path().join(ARCHIVE_FILE).exists());

        let file_a = dir.path().join("ep1.mkv");
        let file_b = dir.path().join("ep2.mkv");
        std::fs::write(&file_a, b"video-a").unwrap();
        std::fs::write(&file_b, b"video-b").unwrap();

        archive
            .record(ArchiveEntry {
                ids: ids(&["G1"]),
                path: file_a.clone(),
                ..Default::default()
            })
            .unwrap();
        archive
            .record(ArchiveEntry {
                ids: ids(&["G2"]),
                path: file_b.clone(),
                ..Default::default()
            })
            .unwrap();

        let listed = archive.list().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|(_, exists)| *exists));
        assert_eq!(archive.remove_missing().unwrap(), 0);

        // Remove ep2 from disk; list should report it as missing.
        std::fs::remove_file(&file_b).unwrap();
        let listed = archive.list().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].0.ids, ids(&["G1"]));
        assert!(listed[0].1);
        assert_eq!(listed[1].0.ids, ids(&["G2"]));
        assert!(!listed[1].1);

        // Prune missing entries atomically.
        assert_eq!(archive.remove_missing().unwrap(), 1);
        let listed = archive.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0.ids, ids(&["G1"]));
        assert!(listed[0].1);
        assert_eq!(archive.remove_missing().unwrap(), 0);

        // Remove remaining entry explicitly by path / ID.
        let removed = archive.remove_entry(Some(&file_a), &[]).unwrap();
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().ids, ids(&["G1"]));
        assert!(archive.list().unwrap().is_empty());
        assert!(archive.remove_entry(None, &ids(&["G1"])).unwrap().is_none());
    }
}

//! Automatic ASS subtitle font resolution:
//! 1. Local search across configured `font_dirs`, the `crdl` font cache, and
//!    system font directories (all weights/styles of every matched family).
//! 2. Automatic download & local caching (`<config_dir>/fonts/`) from
//!    Crunchyroll's static `libass-fonts` CDN and, as a secondary fallback,
//!    Google Fonts (requesting TrueType `.ttf` assets compatible with `libass`).
//! 3. Metric-compatible local fallback aliases (e.g. `Liberation Sans` for
//!    `Arial`, `Carlito` for `Calibri`) when online download is unavailable.
//! 4. Clear reporting of any still-missing font names.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use futures::{stream, StreamExt};
use reqwest::{header, Client};

use crate::{
    config::{default_config_path, DEFAULT_API_BASE},
    fontfaces::{face_gaps, read_sfnt_faces, FaceGap, FaceRequest, GapKind, SfntFace},
    mux,
    util::sanitize_component,
};

/// Faces of the given font files (blocking file reads).
fn faces_of(paths: &[PathBuf]) -> Vec<SfntFace> {
    paths.iter().flat_map(|p| read_sfnt_faces(p)).collect()
}

/// Face gaps of `requests` against `paths`, without families listed in
/// `skip_families` (missing or substituted families are reported elsewhere).
async fn gaps_for(
    requests: &[FaceRequest],
    paths: &[PathBuf],
    skip_families: &HashSet<String>,
) -> Vec<FaceGap> {
    let requests: Vec<FaceRequest> = requests
        .iter()
        .filter(|r| !skip_families.contains(&crate::fontfaces::font_key(&r.family)))
        .cloned()
        .collect();
    let paths = paths.to_vec();
    tokio::task::spawn_blocking(move || face_gaps(&requests, &faces_of(&paths)))
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|g| g.kind != GapKind::Missing)
        .collect()
}

pub const CRUNCHYROLL_FONTS_BASE: &str =
    "https://static.crunchyroll.com/vilos-v2/web/vilos/assets/libass-fonts";
const GOOGLE_FONTS_CSS2_BASE: &str = "https://fonts.googleapis.com/css2";
const MAX_FONT_BYTES: usize = 25 * 1024 * 1024;
const FONT_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Result of resolving ASS font dependencies for an episode.
#[derive(Debug, Clone, Default)]
pub struct FontResolution {
    /// Local font files to attach to the MKV (deduplicated).
    pub attached: Vec<PathBuf>,
    /// Fonts freshly downloaded into the local cache during this run.
    pub downloaded: Vec<String>,
    /// Metric-compatible substitutions used: `(requested, substitute_family)`.
    pub fallbacks: Vec<(String, String)>,
    /// Fonts that could not be found locally, downloaded, or substituted.
    pub missing: Vec<String>,
    /// Faces (regular/bold/italic) the subtitles use that no attached file
    /// provides exactly, for families that are otherwise available.
    pub face_gaps: Vec<FaceGap>,
}

/// Requested fonts that are not available as the original: missing entirely or
/// replaced by a metric-compatible look-alike. Sorted, without duplicates.
pub fn not_original(res: &FontResolution) -> Vec<String> {
    let mut names: Vec<String> = res
        .missing
        .iter()
        .cloned()
        .chain(res.fallbacks.iter().map(|(requested, _)| requested.clone()))
        .chain(
            res.face_gaps
                .iter()
                .filter(|g| g.kind == GapKind::WrongWeight)
                .map(|g| g.request.to_string()),
        )
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

/// Persistent local cache folder for auto-downloaded ASS fonts (next to
/// `config.toml`, i.e. `~/.config/crdl-rs/fonts` on Linux/macOS or
/// `%APPDATA%\crdl-rs\fonts` on Windows).
pub fn font_cache_dir() -> PathBuf {
    default_config_path()
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("fonts"))
        .unwrap_or_else(|| PathBuf::from(".config/crdl-rs/fonts"))
}

/// Verifies that `bytes` looks like a valid OpenType/TrueType SFNT or TTC font
/// file (and not an HTML error page or empty response).
pub fn is_valid_sfnt_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || bytes.len() > MAX_FONT_BYTES {
        return false;
    }
    matches!(
        &bytes[0..4],
        [0x00, 0x01, 0x00, 0x00] | b"OTTO" | b"true" | b"ttcf"
    )
}

fn normalize_key(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Known font files hosted on Crunchyroll's static Vilos `libass-fonts` CDN.
pub fn crunchyroll_cdn_files(font_name: &str) -> Option<&'static [&'static str]> {
    let key = normalize_key(font_name);
    let files: &'static [&'static str] = match key.as_str() {
        "adobearabic" | "adobearabicbold" => &[
            "AdobeArabic-Bold.otf",
            "AdobeArabic-Regular.otf",
            "AdobeArabic-Italic.otf",
            "AdobeArabic-BoldItalic.otf",
        ],
        "andalemono" => &["andalemo.ttf"],
        "arial" | "arialbold" | "arialitalic" => {
            &["arial.ttf", "arialbd.ttf", "ariali.ttf", "arialbi.ttf"]
        }
        "arialblack" => &["ariblk.ttf"],
        "arialunicodems" => &["arialuni.ttf"],
        "comicsansms" | "comicsans" => &["comic.ttf", "comicbd.ttf"],
        "couriernew" | "courier" => &["cour.ttf", "courbd.ttf", "couri.ttf", "courbi.ttf"],
        "dejavulgcsans" | "dejavusans" => &[
            "DejaVuLGCSans.ttf",
            "DejaVuLGCSans-Bold.ttf",
            "DejaVuLGCSans-Oblique.ttf",
            "DejaVuLGCSans-BoldOblique.ttf",
        ],
        "dejavulgcsanscondensed" | "dejavusanscondensed" => &[
            "DejaVuLGCSansCondensed.ttf",
            "DejaVuLGCSansCondensed-Bold.ttf",
            "DejaVuLGCSansCondensed-Oblique.ttf",
            "DejaVuLGCSansCondensed-BoldOblique.ttf",
        ],
        "dejavulgcsansmono" | "dejavusansmono" => &[
            "DejaVuLGCSansMono.ttf",
            "DejaVuLGCSansMono-Bold.ttf",
            "DejaVuLGCSansMono-Oblique.ttf",
            "DejaVuLGCSansMono-BoldOblique.ttf",
        ],
        "dejavulgcserif" | "dejavuserif" => &[
            "DejaVuLGCSerif.ttf",
            "DejaVuLGCSerif-Bold.ttf",
            "DejaVuLGCSerif-Italic.ttf",
            "DejaVuLGCSerif-BoldItalic.ttf",
        ],
        "georgia" => &[
            "georgia.ttf",
            "georgiab.ttf",
            "georgiai.ttf",
            "georgiaz.ttf",
        ],
        "impact" => &["impact.ttf"],
        "notosans" => &[
            "NotoSans-Regular.ttf",
            "NotoSans-Bold.ttf",
            "NotoSans-Italic.ttf",
            "NotoSans-BoldItalic.ttf",
        ],
        "rubik" | "rubikregular" | "rubikbold" => &[
            "Rubik-Regular.ttf",
            "Rubik-Bold.ttf",
            "Rubik-Italic.ttf",
            "Rubik-BoldItalic.ttf",
            "Rubik-Medium.ttf",
            "Rubik-Black.ttf",
        ],
        "tahoma" => &["tahoma.ttf", "tahomabd.ttf"],
        "timesnewroman" | "times" => &["times.ttf", "timesbd.ttf", "timesi.ttf", "timesbi.ttf"],
        "trebuchetms" | "trebuchet" => {
            &["trebuc.ttf", "trebucbd.ttf", "trebucit.ttf", "trebucbi.ttf"]
        }
        "verdana" => &[
            "verdana.ttf",
            "verdanab.ttf",
            "verdanai.ttf",
            "verdanaz.ttf",
        ],
        "webdings" => &["webdings.ttf"],
        _ => return None,
    };
    Some(files)
}

/// Metric-compatible local fallback families for common proprietary fonts.
pub fn metric_fallback_families(font_name: &str) -> &'static [&'static str] {
    match normalize_key(font_name).as_str() {
        "arial" | "helvetica" | "helveticaneue" => &["Liberation Sans", "Arimo", "DejaVu Sans"],
        "timesnewroman" | "times" => &["Liberation Serif", "Tinos", "DejaVu Serif"],
        "couriernew" | "courier" => &["Liberation Mono", "Cousine", "DejaVu Sans Mono"],
        "calibri" => &["Carlito", "Lato"],
        "cambria" => &["Caladea"],
        "trebuchetms" | "trebuchet" => &["Fira Sans", "DejaVu Sans", "Liberation Sans"],
        "verdana" | "tahoma" => &["DejaVu Sans", "Liberation Sans"],
        "georgia" => &["DejaVu Serif", "Liberation Serif"],
        "comicsansms" | "comicsans" => &["Comic Neue"],
        "impact" => &["Anton", "Oswald"],
        _ => &[],
    }
}

/// Extracts TrueType/OpenType download URLs from a Google Fonts CSS2 response.
///
/// A URL counts if its path ends in `.ttf`/`.otf` or if its `src` declares
/// `format('truetype')`/`format('opentype')`. The latter matters for licensed
/// families (e.g. Tahoma), which Google serves from extension-less
/// `fonts.gstatic.com/l/font?kit=...` URLs. WOFF/WOFF2 sources are skipped.
pub fn parse_google_fonts_css_urls(css: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = css;
    while let Some(idx) = rest.find("url(") {
        let after = &rest[idx + 4..];
        let Some(end) = after.find(')') else {
            break;
        };
        let raw = after[..end].trim().trim_matches(['"', '\'']);
        rest = &after[end + 1..];

        // The `format(...)` hint belongs to this url() if it follows before
        // the next source (`,`) or the end of the declaration (`;`).
        let decl_end = rest.find([',', ';', '}']).unwrap_or(rest.len());
        let hint = rest[..decl_end].to_ascii_lowercase();
        let declared_sfnt = hint.contains("format('truetype')")
            || hint.contains("format(\"truetype\")")
            || hint.contains("format('opentype')")
            || hint.contains("format(\"opentype\")");

        let lower_path = raw
            .split(['?', '#'])
            .next()
            .unwrap_or(raw)
            .to_ascii_lowercase();
        let sfnt_extension = lower_path.ends_with(".ttf") || lower_path.ends_with(".otf");
        let web_format = lower_path.ends_with(".woff") || lower_path.ends_with(".woff2");

        if (raw.starts_with("https://") || raw.starts_with("http://"))
            && (sfnt_extension || (declared_sfnt && !web_format))
            && seen.insert(raw.to_string())
        {
            urls.push(raw.to_string());
        }
    }
    urls
}

/// ASS styles often name a single face (`"Tahoma Bold"`), while Google Fonts
/// only knows the family (`"Tahoma"`). Returns the family without a trailing
/// style word, or `None` if the name has no such suffix.
pub fn strip_font_style_suffix(font_name: &str) -> Option<&str> {
    const STYLES: &[&str] = &[
        " bold italic",
        " bold oblique",
        " italic",
        " oblique",
        " bold",
        " regular",
    ];
    let lower = font_name.trim().to_ascii_lowercase();
    STYLES.iter().find_map(|style| {
        lower
            .ends_with(style)
            .then(|| font_name.trim()[..lower.len() - style.len()].trim_end())
            .filter(|family| !family.is_empty())
    })
}

/// Resolves all fonts referenced by ASS subtitles:
/// 1. Searches local `extra_dirs`, `cache_dir`, and system font dirs.
/// 2. Downloads missing fonts from Crunchyroll's static CDN (or the mock
///    `api_base_url` during tests) and caches them in `cache_dir`.
/// 3. Falls back to Google Fonts CSS2 (production only) for open-source fonts.
/// 4. Falls back to locally installed metric-compatible families.
///
/// `faces` are the faces the subtitle text is rendered with (see
/// [`crate::fontfaces::extract_ass_font_faces`]). A family that is available
/// locally but lacks a used face is looked up online as well, and remaining
/// gaps are reported in [`FontResolution::face_gaps`].
pub async fn resolve_ass_fonts(
    http: &Client,
    api_base_url: &str,
    font_names: &[String],
    faces: &[FaceRequest],
    extra_dirs: &[PathBuf],
    cache_dir: &Path,
) -> FontResolution {
    let mut font_names = font_names.to_vec();
    for face in faces {
        if !font_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&face.family))
        {
            font_names.push(face.family.clone());
        }
    }
    let mut search_dirs = extra_dirs.to_vec();
    if !search_dirs.contains(&cache_dir.to_path_buf()) {
        search_dirs.push(cache_dir.to_path_buf());
    }

    let names_owned = font_names.clone();
    let dirs_for_scan = search_dirs.clone();
    let (mut attached, missing_local) =
        tokio::task::spawn_blocking(move || mux::discover_font_files(&names_owned, &dirs_for_scan))
            .await
            .unwrap_or_default();

    // Families found locally, but without a face the subtitles use: try to
    // get the complete family online, too.
    let missing_keys: HashSet<String> = missing_local
        .iter()
        .map(|n| crate::fontfaces::font_key(n))
        .collect();
    let local_gaps = gaps_for(faces, &attached, &missing_keys).await;
    let mut incomplete: Vec<String> = Vec::new();
    for gap in &local_gaps {
        if !incomplete
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&gap.request.family))
        {
            incomplete.push(gap.request.family.clone());
        }
    }

    if missing_local.is_empty() && incomplete.is_empty() {
        return FontResolution {
            attached,
            ..Default::default()
        };
    }

    let is_prod = api_base_url.trim().trim_end_matches('/') == DEFAULT_API_BASE;
    let cr_cdn_base = if is_prod {
        CRUNCHYROLL_FONTS_BASE.to_string()
    } else {
        format!(
            "{}/vilos-v2/web/vilos/assets/libass-fonts",
            api_base_url.trim().trim_end_matches('/')
        )
    };

    let mut downloaded = Vec::new();
    let mut still_missing = Vec::new();

    // Stage 2: download missing fonts in bounded parallel batches and cache them.
    let incomplete_keys: HashSet<String> = incomplete
        .iter()
        .map(|n| crate::fontfaces::font_key(n))
        .collect();
    let fetch_results: Vec<(String, Vec<PathBuf>)> = stream::iter(
        missing_local
            .into_iter()
            .chain(incomplete.iter().cloned())
            .collect::<Vec<_>>(),
    )
    .map(|font_name| {
        let http = http.clone();
        let cr_cdn_base = cr_cdn_base.clone();
        let cache_dir = cache_dir.to_path_buf();
        async move {
            let mut paths =
                fetch_from_crunchyroll_cdn(&http, &cr_cdn_base, &font_name, &cache_dir).await;
            if paths.is_empty() && is_prod {
                paths = fetch_from_google_fonts(&http, &font_name, &cache_dir).await;
            }
            (font_name, paths)
        }
    })
    .buffer_unordered(4)
    .collect()
    .await;

    let mut seen_paths: HashSet<PathBuf> = attached
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();

    for (font_name, paths) in fetch_results {
        let was_incomplete = incomplete_keys.contains(&crate::fontfaces::font_key(&font_name));
        if paths.is_empty() {
            // A family that exists locally is not missing, just incomplete.
            if !was_incomplete {
                still_missing.push(font_name);
            }
        } else {
            downloaded.push(font_name);
            for path in paths {
                let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if seen_paths.insert(canon) {
                    attached.push(path);
                }
            }
        }
    }

    // Stage 3: metric-compatible local fallback families.
    let mut fallbacks = Vec::new();
    let mut final_missing = Vec::new();
    if !still_missing.is_empty() {
        let missing_for_alias = still_missing;
        let dirs_for_alias = search_dirs;
        type AliasMatch = (String, Option<(String, Vec<PathBuf>)>);
        let alias_results: Vec<AliasMatch> = tokio::task::spawn_blocking(move || {
            missing_for_alias
                .into_iter()
                .map(|font_name| {
                    for &alias in metric_fallback_families(&font_name) {
                        let (found, _) =
                            mux::discover_font_files(&[alias.to_string()], &dirs_for_alias);
                        if !found.is_empty() {
                            return (font_name, Some((alias.to_string(), found)));
                        }
                    }
                    (font_name, None)
                })
                .collect()
        })
        .await
        .unwrap_or_default();

        for (font_name, matched) in alias_results {
            match matched {
                Some((alias, paths)) => {
                    fallbacks.push((font_name, alias));
                    for path in paths {
                        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                        if seen_paths.insert(canon) {
                            attached.push(path);
                        }
                    }
                }
                None => final_missing.push(font_name),
            }
        }
    }

    let skip: HashSet<String> = final_missing
        .iter()
        .chain(fallbacks.iter().map(|(requested, _)| requested))
        .map(|n| crate::fontfaces::font_key(n))
        .collect();
    let face_gaps = gaps_for(faces, &attached, &skip).await;

    FontResolution {
        attached,
        downloaded,
        fallbacks,
        missing: final_missing,
        face_gaps,
    }
}

async fn fetch_from_crunchyroll_cdn(
    http: &Client,
    cdn_base: &str,
    font_name: &str,
    cache_dir: &Path,
) -> Vec<PathBuf> {
    let Some(files) = crunchyroll_cdn_files(font_name) else {
        return Vec::new();
    };
    let mut saved = Vec::new();
    for &filename in files {
        let dest = cache_dir.join(sanitize_component(filename));
        if dest.is_file() {
            if let Ok(bytes) = tokio::fs::read(&dest).await {
                if is_valid_sfnt_bytes(&bytes) {
                    saved.push(dest);
                    continue;
                }
            }
        }
        let url = format!("{}/{filename}", cdn_base.trim_end_matches('/'));
        if let Some(path) = download_and_cache_font(http, &url, &dest).await {
            saved.push(path);
        }
    }
    saved
}

async fn fetch_from_google_fonts(http: &Client, font_name: &str, cache_dir: &Path) -> Vec<PathBuf> {
    let saved = fetch_google_family(http, font_name, cache_dir).await;
    if !saved.is_empty() {
        return saved;
    }
    // "Tahoma Bold" -> family "Tahoma" (all weights/styles are requested).
    match strip_font_style_suffix(font_name) {
        Some(family) => fetch_google_family(http, family, cache_dir).await,
        None => saved,
    }
}

async fn fetch_google_family(http: &Client, font_name: &str, cache_dir: &Path) -> Vec<PathBuf> {
    let cleaned = font_name.trim();
    if cleaned.is_empty() || cleaned.len() > 80 {
        return Vec::new();
    }
    let encoded: String = url::form_urlencoded::byte_serialize(cleaned.as_bytes()).collect();
    // Try full regular/bold/italic weights first, falling back to basic family request.
    let css_urls = [
        format!("{GOOGLE_FONTS_CSS2_BASE}?family={encoded}:ital,wght@0,400;0,700;1,400;1,700"),
        format!("{GOOGLE_FONTS_CSS2_BASE}?family={encoded}"),
    ];
    let mut font_urls = Vec::new();
    for css_url in &css_urls {
        // Use a simple non-WOFF2 User-Agent so Google Fonts serves `.ttf`
        // (TrueType) URLs natively supported by libass/MKV.
        let Ok(resp) = http
            .get(css_url)
            .timeout(FONT_FETCH_TIMEOUT)
            .header(header::USER_AGENT, "Mozilla/5.0 (compatible; crdl-rs)")
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        if let Ok(css) = resp.text().await {
            font_urls = parse_google_fonts_css_urls(&css);
            if !font_urls.is_empty() {
                break;
            }
        }
    }
    if font_urls.is_empty() {
        return Vec::new();
    }

    let safe_base = sanitize_component(cleaned);
    let mut saved = Vec::new();
    for (idx, url) in font_urls.into_iter().take(6).enumerate() {
        let ext = url
            .split(['?', '#'])
            .next()
            .and_then(|p| Path::new(p).extension())
            .and_then(|e| e.to_str())
            .filter(|e| e.eq_ignore_ascii_case("otf"))
            .unwrap_or("ttf");
        let dest = cache_dir.join(format!("{safe_base}_{idx}.{ext}"));
        if let Ok(bytes) = tokio::fs::read(&dest).await {
            if is_valid_sfnt_bytes(&bytes) {
                saved.push(dest);
                continue;
            }
        }
        if let Some(path) = download_and_cache_font(http, &url, &dest).await {
            saved.push(path);
        }
    }
    saved
}

async fn download_and_cache_font(http: &Client, url: &str, dest: &Path) -> Option<PathBuf> {
    let resp = http
        .get(url)
        .timeout(FONT_FETCH_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if !is_valid_sfnt_bytes(&bytes) {
        return None;
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await.ok()?;
    }
    let tmp = dest.with_extension(format!("font.{}.tmp", uuid::Uuid::new_v4()));
    tokio::fs::write(&tmp, &bytes).await.ok()?;
    if tokio::fs::rename(&tmp, dest).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
        return None;
    }
    Some(dest.to_path_buf())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use tokio::net::TcpListener;

    /// Builds a minimal valid SFNT TrueType font containing a `name` table.
    pub(crate) fn synthetic_ttf(family: &str) -> Vec<u8> {
        let utf16: Vec<u8> = family
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        let mut name_table = Vec::new();
        name_table.extend_from_slice(&0u16.to_be_bytes());
        name_table.extend_from_slice(&1u16.to_be_bytes());
        name_table.extend_from_slice(&18u16.to_be_bytes());
        name_table.extend_from_slice(&3u16.to_be_bytes()); // Windows
        name_table.extend_from_slice(&1u16.to_be_bytes()); // Unicode BMP
        name_table.extend_from_slice(&0x0409u16.to_be_bytes());
        name_table.extend_from_slice(&1u16.to_be_bytes()); // Font Family
        name_table.extend_from_slice(&(utf16.len() as u16).to_be_bytes());
        name_table.extend_from_slice(&0u16.to_be_bytes());
        name_table.extend_from_slice(&utf16);

        let table_offset: u32 = 12 + 16;
        let mut out = Vec::new();
        out.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&16u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(b"name");
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&table_offset.to_be_bytes());
        out.extend_from_slice(&(name_table.len() as u32).to_be_bytes());
        out.extend_from_slice(&name_table);
        out
    }

    #[test]
    fn validates_sfnt_magic_and_rejects_html() {
        assert!(is_valid_sfnt_bytes(&synthetic_ttf("Trebuchet MS")));
        assert!(!is_valid_sfnt_bytes(b"<html>404 Not Found</html>"));
        assert!(!is_valid_sfnt_bytes(b"short"));
    }

    #[test]
    fn parses_google_fonts_css_ttf_urls() {
        let css = r#"
        @font-face {
          font-family: 'Roboto';
          font-style: normal;
          font-weight: 400;
          src: url(https://fonts.gstatic.com/s/roboto/v30/regular.ttf) format('truetype');
        }
        @font-face {
          font-family: 'Roboto';
          font-style: normal;
          font-weight: 700;
          src: url('https://fonts.gstatic.com/s/roboto/v30/bold.ttf') format('truetype');
        }
        @font-face {
          src: url(https://fonts.gstatic.com/s/roboto/v30/skip.woff2) format('woff2');
        }
        "#;
        let urls = parse_google_fonts_css_urls(css);
        assert_eq!(
            urls,
            vec![
                "https://fonts.gstatic.com/s/roboto/v30/regular.ttf",
                "https://fonts.gstatic.com/s/roboto/v30/bold.ttf",
            ]
        );
    }

    #[test]
    fn parses_licensed_google_fonts_kit_urls_by_declared_format() {
        let css = r#"
        @font-face {
          font-family: 'Tahoma';
          font-weight: 400;
          src: url(https://fonts.gstatic.com/l/font?kit=AAA&skey=1&v=v18) format('truetype');
        }
        @font-face {
          font-family: 'Tahoma';
          font-weight: 700;
          src: url(https://fonts.gstatic.com/l/font?kit=BBB&skey=2&v=v18) format("truetype");
        }
        @font-face {
          src: url(https://fonts.gstatic.com/l/font?kit=CCC) format('woff2');
        }
        @font-face {
          src: url(https://fonts.gstatic.com/s/x/v1/a.woff2) format('truetype');
        }
        "#;
        assert_eq!(
            parse_google_fonts_css_urls(css),
            vec![
                "https://fonts.gstatic.com/l/font?kit=AAA&skey=1&v=v18",
                "https://fonts.gstatic.com/l/font?kit=BBB&skey=2&v=v18",
            ]
        );
    }

    #[test]
    fn strips_style_suffix_from_face_names() {
        assert_eq!(strip_font_style_suffix("Tahoma Bold"), Some("Tahoma"));
        assert_eq!(strip_font_style_suffix("Arial Bold Italic"), Some("Arial"));
        assert_eq!(
            strip_font_style_suffix("Trebuchet MS italic"),
            Some("Trebuchet MS")
        );
        assert_eq!(
            strip_font_style_suffix("Noto Sans Regular"),
            Some("Noto Sans")
        );
        assert_eq!(strip_font_style_suffix("Tahoma"), None);
        assert_eq!(strip_font_style_suffix("Bold"), None);
        assert_eq!(strip_font_style_suffix("Comic Sans MS"), None);
    }

    #[tokio::test]
    async fn downloads_caches_and_reuses_crunchyroll_cdn_fonts_and_rejects_corrupt() {
        let trebuc = synthetic_ttf("Trebuchet MS");
        let trebuc_bd = synthetic_ttf("Trebuchet MS");
        let app = Router::new()
            .route(
                "/vilos-v2/web/vilos/assets/libass-fonts/trebuc.ttf",
                get(move || {
                    let b = trebuc.clone();
                    async move { b }
                }),
            )
            .route(
                "/vilos-v2/web/vilos/assets/libass-fonts/trebucbd.ttf",
                get(move || {
                    let b = trebuc_bd.clone();
                    async move { b }
                }),
            )
            .route(
                "/vilos-v2/web/vilos/assets/libass-fonts/impact.ttf",
                get(|| async { "<html>not a font</html>" }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("fonts-cache");
        let http = Client::new();
        let base_url = format!("http://{addr}");

        // Use a font name unlikely to be installed natively on Linux, plus Impact returning HTML.
        let res = resolve_ass_fonts(
            &http,
            &base_url,
            &["Trebuchet MS".into(), "NonExistentAnimeFontXYZ".into()],
            &[],
            &[],
            &cache,
        )
        .await;
        assert!(
            res.attached.iter().any(|p| p.ends_with("trebuc.ttf")) || !res.attached.is_empty(),
            "expected Trebuchet MS to be resolved: {res:?}"
        );
        assert_eq!(res.missing, vec!["NonExistentAnimeFontXYZ"]);

        // Ensure HTML response for Impact is never cached as a corrupt font.
        let bad = fetch_from_crunchyroll_cdn(
            &http,
            &format!("{base_url}/vilos-v2/web/vilos/assets/libass-fonts"),
            "Impact",
            &cache,
        )
        .await;
        assert!(bad.is_empty());
        assert!(!cache.join("impact.ttf").exists());

        server.abort();
    }

    #[tokio::test]
    async fn reports_family_with_only_a_bold_file_as_too_bold() {
        use crate::fontfaces::{tests::synthetic_face_font, FaceRequest};
        let dir = tempfile::tempdir().unwrap();
        let fonts_dir = dir.path().join("fonts");
        fs::create_dir_all(&fonts_dir).unwrap();
        fs::write(
            fonts_dir.join("AdobeArabic-Bold.otf"),
            synthetic_face_font("Adobe Arabic", "Adobe Arabic Bold", 700, 1 << 5),
        )
        .unwrap();
        let faces = vec![
            FaceRequest::regular("adobe arabic"),
            FaceRequest {
                family: "adobe arabic".into(),
                bold: true,
                italic: false,
            },
        ];
        // Not production: the online lookup for the missing face fails.
        let res = resolve_ass_fonts(
            &Client::new(),
            "http://127.0.0.1:1",
            &["adobe arabic".into()],
            &faces,
            &[fonts_dir],
            &dir.path().join("cache"),
        )
        .await;
        assert_eq!(res.attached.len(), 1, "the Bold file is still attached");
        assert!(res.missing.is_empty(), "the family itself is present");
        assert_eq!(res.face_gaps.len(), 1);
        assert_eq!(res.face_gaps[0].kind, GapKind::WrongWeight);
        assert_eq!(not_original(&res), vec!["adobe arabic (Regular)"]);
    }

    #[tokio::test]
    async fn uses_metric_compatible_local_fallback_when_offline() {
        let dir = tempfile::tempdir().unwrap();
        let custom_dir = dir.path().join("custom");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&custom_dir).unwrap();
        let carlito = custom_dir.join("Carlito-Regular.ttf");
        fs::write(&carlito, synthetic_ttf("Carlito")).unwrap();

        let http = Client::new();
        // Unreachable local mock port -> CDN fetch fails -> metric alias Carlito matches Calibri!
        let res = resolve_ass_fonts(
            &http,
            "http://127.0.0.1:1",
            &["Calibri".into()],
            &[],
            &[custom_dir],
            &cache_dir,
        )
        .await;
        assert!(
            res.attached.contains(&carlito)
                || res
                    .fallbacks
                    .iter()
                    .any(|(req, sub)| req == "Calibri" && sub == "Carlito"),
            "expected Carlito fallback or local Calibri: {res:?}"
        );
        assert!(res.missing.is_empty(), "{res:?}");
    }
}

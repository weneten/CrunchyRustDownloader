//! Font *faces* (regular / bold / italic) for ASS subtitles.
//!
//! Matching fonts by family name alone misses cases like "only the Bold file of
//! a family is available": the subtitles would then render all regular text in
//! bold. This module works out which faces the subtitles actually use, which
//! face each font file provides, and how serious a gap between the two is.

use std::{collections::HashSet, fmt, path::Path};

use crate::fonts::strip_font_style_suffix;

/// A face of a font family that the subtitles render text with.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FaceRequest {
    pub family: String,
    pub bold: bool,
    pub italic: bool,
}

impl FaceRequest {
    pub fn regular(family: impl Into<String>) -> Self {
        Self {
            family: family.into(),
            bold: false,
            italic: false,
        }
    }

    pub fn style_name(&self) -> &'static str {
        match (self.bold, self.italic) {
            (false, false) => "Regular",
            (true, false) => "Bold",
            (false, true) => "Italic",
            (true, true) => "Bold Italic",
        }
    }
}

impl fmt::Display for FaceRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.family, self.style_name())
    }
}

/// Normalised font name: case, spaces, `-` and `_` do not matter.
pub fn font_key(name: &str) -> String {
    name.trim()
        .trim_start_matches('@')
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

// ---------------------------------------------------------------------------
// ASS parsing
// ---------------------------------------------------------------------------

/// ASS `Bold` values: `-1`/`1` mean bold, `0` regular, larger numbers are a
/// weight (libass semantics).
fn ass_bold(value: &str) -> Option<bool> {
    let v: i64 = value.trim().parse().ok()?;
    Some(match v {
        0 => false,
        1 | -1 => true,
        w => w >= 600,
    })
}

fn ass_flag(value: &str) -> Option<bool> {
    value.trim().parse::<i64>().ok().map(|v| v != 0)
}

#[derive(Debug, Clone, Default)]
struct FaceState {
    font: String,
    bold: bool,
    italic: bool,
}

/// Applies the override tags of one `{...}` block to `state`.
fn apply_override_block(
    block: &str,
    state: &mut FaceState,
    line_style: &FaceState,
    styles: &std::collections::HashMap<String, FaceState>,
    drawing: &mut bool,
) {
    for raw in block.split('\\').skip(1) {
        let tag = raw.trim().trim_end_matches(')').trim();
        if let Some(name) = tag.strip_prefix("fn") {
            let name = name.trim();
            state.font = if name.is_empty() {
                line_style.font.clone()
            } else {
                name.to_string()
            };
        } else if let Some(rest) = tag.strip_prefix('b') {
            // \b0, \b1, \b700, or bare \b (reset). Skip \blur, \bord, \be.
            if rest.is_empty() {
                state.bold = line_style.bold;
            } else if rest.chars().all(|c| c.is_ascii_digit()) {
                if let Some(bold) = ass_bold(rest) {
                    state.bold = bold;
                }
            }
        } else if let Some(rest) = tag.strip_prefix('i') {
            // \i0, \i1, bare \i. Skip \iclip.
            if rest.is_empty() {
                state.italic = line_style.italic;
            } else if rest.chars().all(|c| c.is_ascii_digit()) {
                if let Some(italic) = ass_flag(rest) {
                    state.italic = italic;
                }
            }
        } else if let Some(rest) = tag.strip_prefix('p') {
            // \p1.. switches to vector drawing (no font), \p0 back to text.
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                *drawing = rest.parse::<u32>().unwrap_or(0) > 0;
            }
        } else if let Some(rest) = tag.strip_prefix('r') {
            let name = rest.trim();
            *state = if name.is_empty() {
                line_style.clone()
            } else {
                styles
                    .get(&name.to_lowercase())
                    .cloned()
                    .unwrap_or_else(|| line_style.clone())
            };
        }
    }
}

fn has_visible_text(segment: &str) -> bool {
    let cleaned = segment
        .replace("\\N", "")
        .replace("\\n", "")
        .replace("\\h", "");
    cleaned.chars().any(|c| !c.is_whitespace())
}

/// Faces the subtitle text is rendered with: style defaults of the styles that
/// dialogue lines use, adjusted by inline `\fn`, `\b`, `\i` and `\r` tags.
/// Vector drawings (`\p1`) need no font and are ignored.
pub fn extract_ass_font_faces(ass_bytes: &[u8]) -> Vec<FaceRequest> {
    use std::collections::HashMap;

    let text = String::from_utf8_lossy(ass_bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);

    #[derive(PartialEq)]
    enum Section {
        Other,
        Styles,
        Events,
    }
    let mut section = Section::Other;
    let mut style_cols: Option<(usize, usize, Option<usize>, Option<usize>)> = None;
    let mut event_cols: Option<(usize, usize, usize)> = None; // style, text, count
    let mut styles: HashMap<String, FaceState> = HashMap::new();
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    let mut record = |state: &FaceState| {
        let family = state.font.trim().trim_start_matches('@').trim();
        if family.is_empty() {
            return;
        }
        let req = FaceRequest {
            family: family.to_string(),
            bold: state.bold,
            italic: state.italic,
        };
        if seen.insert((font_key(family), req.bold, req.italic)) {
            out.push(req);
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line[1..line.len() - 1].trim().to_ascii_lowercase();
            section = match header.as_str() {
                "v4+ styles" | "v4 styles" => Section::Styles,
                "events" => Section::Events,
                _ => Section::Other,
            };
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        match section {
            Section::Styles if key == "format" => {
                let cols: Vec<String> = rest.split(',').map(|c| c.trim().to_lowercase()).collect();
                let pos = |name: &str| cols.iter().position(|c| c == name);
                if let (Some(n), Some(f)) = (pos("name"), pos("fontname")) {
                    style_cols = Some((n, f, pos("bold"), pos("italic")));
                }
            }
            Section::Styles if key == "style" => {
                let Some((n, f, b, i)) = style_cols else {
                    continue;
                };
                let fields: Vec<&str> = rest.split(',').collect();
                let (Some(name), Some(font)) = (fields.get(n), fields.get(f)) else {
                    continue;
                };
                let state = FaceState {
                    font: font.trim().to_string(),
                    bold: b
                        .and_then(|i| fields.get(i))
                        .and_then(|v| ass_bold(v))
                        .unwrap_or(false),
                    italic: i
                        .and_then(|i| fields.get(i))
                        .and_then(|v| ass_flag(v))
                        .unwrap_or(false),
                };
                styles.insert(name.trim().to_lowercase(), state);
            }
            Section::Events if key == "format" => {
                let cols: Vec<String> = rest.split(',').map(|c| c.trim().to_lowercase()).collect();
                let pos = |name: &str| cols.iter().position(|c| c == name);
                if let (Some(s), Some(t)) = (pos("style"), pos("text")) {
                    event_cols = Some((s, t, cols.len()));
                }
            }
            Section::Events if key == "dialogue" => {
                let (style_idx, text_idx, count) = event_cols.unwrap_or((3, 9, 10));
                let fields: Vec<&str> = rest.splitn(count, ',').collect();
                let style_name = fields
                    .get(style_idx)
                    .map(|s| s.trim().trim_start_matches('*').to_lowercase())
                    .unwrap_or_default();
                let line_style = styles
                    .get(&style_name)
                    .or_else(|| styles.get("default"))
                    .cloned()
                    .unwrap_or_default();
                let Some(body) = fields.get(text_idx) else {
                    continue;
                };

                let mut state = line_style.clone();
                let mut drawing = false;
                let mut rest = *body;
                loop {
                    let (segment, after) = match rest.find('{') {
                        Some(open) => (&rest[..open], Some(&rest[open..])),
                        None => (rest, None),
                    };
                    if !drawing && has_visible_text(segment) {
                        record(&state);
                    }
                    let Some(after) = after else { break };
                    let Some(close) = after.find('}') else { break };
                    apply_override_block(
                        &after[1..close],
                        &mut state,
                        &line_style,
                        &styles,
                        &mut drawing,
                    );
                    rest = &after[close + 1..];
                }
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Font file faces
// ---------------------------------------------------------------------------

/// One face of a font file (a `.ttc` can hold several).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SfntFace {
    /// Normalised family names (name IDs 1, 16, 21, and the full name with a
    /// trailing style word removed, for fonts with an empty family name).
    pub families: HashSet<String>,
    /// Normalised full and PostScript names (name IDs 4 and 6).
    pub full_names: HashSet<String>,
    /// Family and full names as written in the file (name IDs 1, 4, 16, 21).
    pub names: Vec<String>,
    pub bold: bool,
    pub italic: bool,
}

fn be_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes([
        *b.get(at)?,
        *b.get(at + 1)?,
        *b.get(at + 2)?,
        *b.get(at + 3)?,
    ]))
}

fn find_table<'a>(data: &'a [u8], font_offset: usize, tag: &[u8; 4]) -> Option<&'a [u8]> {
    let num_tables = be_u16(data, font_offset + 4)? as usize;
    for i in 0..num_tables.min(512) {
        let rec = font_offset + 12 + i * 16;
        if data.get(rec..rec + 4)? == tag {
            let off = be_u32(data, rec + 8)? as usize;
            let len = be_u32(data, rec + 12)? as usize;
            return data.get(off..off.checked_add(len)?);
        }
    }
    None
}

fn parse_face(data: &[u8], font_offset: usize) -> Option<SfntFace> {
    let mut face = SfntFace::default();

    let name = find_table(data, font_offset, b"name")?;
    let count = be_u16(name, 2)? as usize;
    let storage = be_u16(name, 4)? as usize;
    let mut full_raw = Vec::new();
    for i in 0..count {
        let rec = 6 + i * 12;
        let (Some(platform), Some(encoding), Some(name_id), Some(len), Some(off)) = (
            be_u16(name, rec),
            be_u16(name, rec + 2),
            be_u16(name, rec + 6),
            be_u16(name, rec + 8),
            be_u16(name, rec + 10),
        ) else {
            break;
        };
        if !matches!(name_id, 1 | 4 | 6 | 16 | 21) {
            continue;
        }
        let start = storage + off as usize;
        let Some(raw) = name.get(start..start + len as usize) else {
            continue;
        };
        let value = match (platform, encoding) {
            (3, _) | (0, _) => String::from_utf16_lossy(
                &raw.chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect::<Vec<_>>(),
            ),
            (1, 0) => raw.iter().map(|&b| b as char).collect(),
            _ => continue,
        };
        let value = value.trim_matches(|c: char| c == '\0' || c.is_whitespace());
        if value.is_empty() {
            continue;
        }
        if name_id != 6 && !face.names.iter().any(|n| n == value) {
            face.names.push(value.to_string());
        }
        match name_id {
            4 | 6 => {
                face.full_names.insert(font_key(value));
                if name_id == 4 {
                    full_raw.push(value.to_string());
                }
            }
            _ => {
                face.families.insert(font_key(value));
            }
        }
    }
    // Some web/licensed fonts leave the family name empty (e.g. Google's
    // Tahoma); derive it from the full name then. Only then: a localized full
    // name such as "Trebuchet MS Fett" (German for Bold) is no family of its
    // own, it names the bold face.
    let family_known = !face.families.is_empty();
    for full in full_raw.iter().filter(|_| !family_known) {
        let family = strip_font_style_suffix(full).unwrap_or(full);
        face.families.insert(font_key(family));
    }

    let mut bold_known = false;
    if let Some(os2) = find_table(data, font_offset, b"OS/2") {
        let weight = be_u16(os2, 4).unwrap_or(400);
        let selection = be_u16(os2, 62).unwrap_or(0);
        face.bold = selection & (1 << 5) != 0 || weight >= 600;
        face.italic = selection & 1 != 0 || selection & (1 << 9) != 0;
        bold_known = true;
    }
    if let Some(head) = find_table(data, font_offset, b"head") {
        let mac_style = be_u16(head, 44).unwrap_or(0);
        if !bold_known {
            face.bold = mac_style & 1 != 0;
        }
        face.italic |= mac_style & 2 != 0;
    }
    Some(face)
}

/// Reads every face of a `.ttf`/`.otf`/`.ttc` file. Unreadable files yield
/// an empty list.
pub fn read_sfnt_faces(path: &Path) -> Vec<SfntFace> {
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    read_sfnt_faces_from_bytes(&data)
}

pub fn read_sfnt_faces_from_bytes(data: &[u8]) -> Vec<SfntFace> {
    let Some(tag) = data.get(0..4) else {
        return Vec::new();
    };
    let offsets: Vec<usize> = if tag == b"ttcf" {
        let n = be_u32(data, 8).unwrap_or(0).min(256) as usize;
        (0..n)
            .filter_map(|i| be_u32(data, 12 + i * 4).map(|o| o as usize))
            .collect()
    } else {
        vec![0]
    };
    offsets
        .into_iter()
        .filter_map(|off| parse_face(data, off))
        .collect()
}

// ---------------------------------------------------------------------------
// Comparing requests with available faces
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapKind {
    /// No face of the family is available at all.
    Missing,
    /// Only heavier faces exist (e.g. just Bold for regular text): text would
    /// render too bold. Counts as "not original".
    WrongWeight,
    /// The exact face is missing, but the player can synthesise it from a
    /// lighter/upright face (fake bold/italic). Only worth a note.
    Synthesized,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaceGap {
    pub request: FaceRequest,
    pub kind: GapKind,
}

/// Compares the faces the subtitles use with the faces available.
pub fn face_gaps(requests: &[FaceRequest], available: &[SfntFace]) -> Vec<FaceGap> {
    let mut gaps = Vec::new();
    let mut seen = HashSet::new();
    for req in requests {
        let key = font_key(&req.family);
        if key.is_empty() || !seen.insert((key.clone(), req.bold, req.italic)) {
            continue;
        }
        let family: Vec<&SfntFace> = available
            .iter()
            .filter(|f| f.families.contains(&key))
            .collect();
        let kind = if family.is_empty() {
            // A style row may name one face directly ("Arial Bold").
            if available.iter().any(|f| f.full_names.contains(&key)) {
                continue;
            }
            GapKind::Missing
        } else if family
            .iter()
            .any(|f| f.bold == req.bold && f.italic == req.italic)
        {
            continue;
        } else if family
            .iter()
            .any(|f| f.bold == req.bold || (req.bold && !f.bold))
        {
            GapKind::Synthesized
        } else {
            GapKind::WrongWeight
        };
        gaps.push(FaceGap {
            request: req.clone(),
            kind,
        });
    }
    gaps
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const HEADER: &str = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n";

    fn style(name: &str, font: &str, bold: i32, italic: i32) -> String {
        format!("Style: {name},{font},20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,{bold},{italic},0,0,100,100,0,0,1,2,0,2,10,10,10,1\n")
    }

    fn dialogue(style: &str, text: &str) -> String {
        format!("Dialogue: 0,0:00:00.00,0:00:01.00,{style},,0,0,0,,{text}\n")
    }

    fn ass(styles: &[String], events: &[String]) -> Vec<u8> {
        let mut s = HEADER.to_string();
        s.extend(styles.iter().cloned());
        s.push_str("\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
        s.extend(events.iter().cloned());
        s.into_bytes()
    }

    fn faces(bytes: &[u8]) -> Vec<String> {
        extract_ass_font_faces(bytes)
            .iter()
            .map(|f| f.to_string())
            .collect()
    }

    #[test]
    fn extracts_faces_from_styles_and_inline_tags() {
        let file = ass(
            &[
                style("Default", "Adobe Arabic", 0, 0),
                style("Sign", "Trebuchet MS", -1, 0),
                style("Unused", "Comic Sans MS", 0, 0),
            ],
            &[
                dialogue("Default", "Hello, world"),
                dialogue("Default", "{\\b1}bold{\\b0} again {\\i1}italic"),
                dialogue("*Sign", "{\\blur2\\bord3}SIGN"),
                dialogue("Default", "{\\fnArial\\b700}heavy{\\r}reset"),
                dialogue("Default", "{\\p1}m 0 0 l 10 10{\\p0}"),
                dialogue("Default", "{\\fnImpact}   \\N  "),
            ],
        );
        assert_eq!(
            faces(&file),
            vec![
                "Adobe Arabic (Regular)",
                "Adobe Arabic (Bold)",
                "Adobe Arabic (Italic)",
                "Trebuchet MS (Bold)",
                "Arial (Bold)",
            ]
        );
    }

    #[test]
    fn rsign_switches_to_named_style() {
        let file = ass(
            &[
                style("Default", "Arial", 0, 0),
                style("Title", "Georgia", 0, -1),
            ],
            &[dialogue("Default", "a{\\rTitle}b")],
        );
        assert_eq!(faces(&file), vec!["Arial (Regular)", "Georgia (Italic)"]);
    }

    fn face(family: &str, full: &str, bold: bool, italic: bool) -> SfntFace {
        SfntFace {
            families: [font_key(family)].into_iter().collect(),
            full_names: [font_key(full)].into_iter().collect(),
            bold,
            italic,
            ..Default::default()
        }
    }

    #[test]
    fn localized_full_name_is_a_face_not_a_family() {
        // Microsoft's Trebuchet Bold carries "Trebuchet MS Fett" as its German full name.
        let font = synthetic_face_font_with_full_names(
            "Trebuchet MS",
            &["Trebuchet MS Bold", "Trebuchet MS Fett"],
            700,
        );
        let faces = read_sfnt_faces_from_bytes(&font);
        assert_eq!(faces.len(), 1);
        assert!(!faces[0].families.contains("trebuchetmsfett"));
        let gaps = face_gaps(&[FaceRequest::regular("Trebuchet MS Fett")], &faces);
        assert!(gaps.is_empty(), "{gaps:?}");
    }

    #[test]
    fn classifies_face_gaps() {
        let reqs = |list: &[(&str, bool, bool)]| -> Vec<FaceRequest> {
            list.iter()
                .map(|(f, b, i)| FaceRequest {
                    family: f.to_string(),
                    bold: *b,
                    italic: *i,
                })
                .collect()
        };
        let bold_only = [face("Adobe Arabic", "Adobe Arabic Bold", true, false)];
        let regular_only = [face("Adobe Arabic", "Adobe Arabic", false, false)];

        // Only Bold available, regular text requested: renders too bold.
        let gaps = face_gaps(&reqs(&[("adobe arabic", false, false)]), &bold_only);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].kind, GapKind::WrongWeight);

        // Bold/italic requested, only Regular available: synthesised.
        let gaps = face_gaps(
            &reqs(&[("Adobe Arabic", true, false), ("Adobe Arabic", false, true)]),
            &regular_only,
        );
        assert!(gaps.iter().all(|g| g.kind == GapKind::Synthesized));
        assert_eq!(gaps.len(), 2);

        // Exact face, full-name match, and missing family.
        let gaps = face_gaps(
            &reqs(&[
                ("Adobe Arabic", false, false),
                ("Adobe Arabic Bold", false, false),
                ("Arial Unicode MS", false, false),
            ]),
            &[regular_only[0].clone(), bold_only[0].clone()],
        );
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].kind, GapKind::Missing);
        assert_eq!(gaps[0].request.family, "Arial Unicode MS");
    }

    /// Minimal SFNT with `name`, `OS/2` and `head` tables.
    pub(crate) fn synthetic_face_font(
        family: &str,
        full: &str,
        weight: u16,
        selection: u16,
    ) -> Vec<u8> {
        synthetic_font(family, &[full], weight, selection)
    }

    /// A bold (`weight`) face with several full names (name ID 4), as in
    /// fonts that carry localized names.
    fn synthetic_face_font_with_full_names(family: &str, fulls: &[&str], weight: u16) -> Vec<u8> {
        synthetic_font(family, fulls, weight, 1 << 5)
    }

    fn synthetic_font(family: &str, fulls: &[&str], weight: u16, selection: u16) -> Vec<u8> {
        let enc = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect() };
        let mut records: Vec<(u16, u16, Vec<u8>)> = vec![(0x0409, 1, enc(family))];
        let langs = [0x0409u16, 0x0407, 0x040c, 0x0410];
        for (i, full) in fulls.iter().enumerate() {
            records.push((langs[i % langs.len()], 4, enc(full)));
        }
        let mut name = Vec::new();
        name.extend_from_slice(&0u16.to_be_bytes());
        name.extend_from_slice(&(records.len() as u16).to_be_bytes());
        name.extend_from_slice(&(6u16 + 12 * records.len() as u16).to_be_bytes());
        let mut off = 0usize;
        for (lang, id, data) in &records {
            for v in [3u16, 1, *lang, *id, data.len() as u16, off as u16] {
                name.extend_from_slice(&v.to_be_bytes());
            }
            off += data.len();
        }
        for (_, _, data) in &records {
            name.extend_from_slice(data);
        }

        let mut os2 = vec![0u8; 78];
        os2[4..6].copy_from_slice(&weight.to_be_bytes());
        os2[62..64].copy_from_slice(&selection.to_be_bytes());
        let head = vec![0u8; 54];

        let tables: [(&[u8; 4], &Vec<u8>); 3] =
            [(b"OS/2", &os2), (b"head", &head), (b"name", &name)];
        let mut out = Vec::new();
        out.extend_from_slice(&[0, 1, 0, 0]);
        out.extend_from_slice(&(tables.len() as u16).to_be_bytes());
        out.extend_from_slice(&[0u8; 6]);
        let mut offset = 12 + 16 * tables.len();
        let mut body = Vec::new();
        for (tag, data) in tables {
            out.extend_from_slice(tag);
            out.extend_from_slice(&0u32.to_be_bytes());
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            body.extend_from_slice(data);
            offset += data.len();
        }
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn reads_weight_and_style_from_font_files() {
        let bold = read_sfnt_faces_from_bytes(&synthetic_face_font(
            "Adobe Arabic",
            "Adobe Arabic Bold",
            700,
            1 << 5,
        ));
        assert_eq!(bold.len(), 1);
        assert!(bold[0].bold && !bold[0].italic);
        assert!(bold[0].families.contains("adobearabic"));
        assert!(bold[0].full_names.contains("adobearabicbold"));

        let italic = read_sfnt_faces_from_bytes(&synthetic_face_font("X", "X Italic", 400, 1));
        assert!(!italic[0].bold && italic[0].italic);

        // Empty family name: derived from the full name minus the style word.
        let tahoma_bold =
            read_sfnt_faces_from_bytes(&synthetic_face_font("", "Tahoma Bold", 700, 0));
        assert!(tahoma_bold[0].families.contains("tahoma"));
        assert!(tahoma_bold[0].bold);
    }
}

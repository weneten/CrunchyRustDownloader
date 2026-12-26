//! Corrects obvious typos in the font names of ASS subtitles.
//!
//! Subtitles sometimes name a font that cannot exist, e.g. `Trebuchet MS Bo9ld`.
//! Players look fonts up by name, so such text falls back to some default font.
//! When a missing name is exactly one edit (insertion, deletion, substitution or
//! swap of two neighbours) away from the name of a font that is available, and
//! no other available name is that close, the subtitles are rewritten to use
//! the available name. Short names are never corrected: one edit changes too
//! much of them.

use std::collections::BTreeMap;

use crate::fontfaces::{font_key, SfntFace};

/// Shortest normalised name that may be corrected.
const MIN_KEY_LEN: usize = 8;

/// Optimal string alignment distance, stopping early once it exceeds `limit`.
fn edit_distance(a: &[char], b: &[char], limit: usize) -> usize {
    if a.len().abs_diff(b.len()) > limit {
        return limit + 1;
    }
    let mut prev2: Vec<usize> = Vec::new();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                cur[j] = cur[j].min(prev2[j - 2] + 1);
            }
        }
        if cur.iter().min().copied().unwrap_or(0) > limit {
            return limit + 1;
        }
        prev2 = std::mem::replace(&mut prev, cur);
    }
    prev[b.len()]
}

/// The family and full names of `faces`, as written in the font files.
pub fn display_names(faces: &[SfntFace]) -> Vec<String> {
    faces.iter().flat_map(|f| f.names.iter().cloned()).collect()
}

/// For each missing font name with exactly one close available name, the
/// pair `(missing, available)`. `available` are display names of fonts that
/// will be in the MKV.
pub fn typo_fixes(missing: &[String], available: &[String]) -> Vec<(String, String)> {
    // One display name per normalised key.
    let mut candidates: BTreeMap<String, &str> = BTreeMap::new();
    for name in available {
        let key = font_key(name);
        if key.chars().count() >= MIN_KEY_LEN {
            candidates.entry(key).or_insert(name.as_str());
        }
    }
    let mut fixes = Vec::new();
    for name in missing {
        let key = font_key(name);
        if key.chars().count() < MIN_KEY_LEN || candidates.contains_key(&key) {
            continue;
        }
        let chars: Vec<char> = key.chars().collect();
        let close: Vec<&str> = candidates
            .iter()
            .filter(|(cand, _)| {
                let cand: Vec<char> = cand.chars().collect();
                edit_distance(&chars, &cand, 1) == 1
            })
            .map(|(_, display)| *display)
            .collect();
        if let [only] = close.as_slice() {
            fixes.push((name.clone(), (*only).to_string()));
        }
    }
    fixes
}

/// The replacement for a font name field, keeping a leading `@` (vertical
/// text) and the surrounding spaces.
fn replace_font(field: &str, fixes: &[(String, String)]) -> Option<String> {
    let trimmed = field.trim();
    let (at, bare) = match trimmed.strip_prefix('@') {
        Some(rest) => ("@", rest.trim()),
        None => ("", trimmed),
    };
    let key = font_key(bare);
    let (_, to) = fixes.iter().find(|(from, _)| font_key(from) == key)?;
    let lead = &field[..field.len() - field.trim_start().len()];
    let tail = &field[field.trim_end().len()..];
    Some(format!("{lead}{at}{to}{tail}"))
}

/// Rewrites `\fn` tags inside the override blocks of a dialogue text.
fn rewrite_overrides(text: &str, fixes: &[(String, String)]) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}').map(|c| open + c) else {
            break;
        };
        out.push_str(&rest[..=open]);
        let block = &rest[open + 1..close];
        let mut b = block;
        while let Some(pos) = b.find("\\fn") {
            out.push_str(&b[..pos + 3]);
            let value_and_more = &b[pos + 3..];
            let end = value_and_more.find('\\').unwrap_or(value_and_more.len());
            let value = &value_and_more[..end];
            match replace_font(value, fixes) {
                Some(new) => {
                    out.push_str(&new);
                    changed = true;
                }
                None => out.push_str(value),
            }
            b = &value_and_more[end..];
        }
        out.push_str(b);
        out.push('}');
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

/// Applies `fixes` to the style rows and `\fn` tags of an ASS file. `None` if
/// nothing changed or the file is no UTF-8 text.
pub fn rewrite_ass_fonts(ass: &[u8], fixes: &[(String, String)]) -> Option<Vec<u8>> {
    if fixes.is_empty() {
        return None;
    }
    let text = std::str::from_utf8(ass).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut in_styles = false;
    let mut in_events = false;
    let mut fontname_col: Option<usize> = None;
    let mut text_col: Option<usize> = None;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let ending = &line[body.len()..];
        let trimmed = body.trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let header = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
            in_styles = header == "v4+ styles" || header == "v4 styles";
            in_events = header == "events";
            out.push_str(line);
            continue;
        }
        let (kind, value) = match trimmed.split_once(':') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v),
            None => (String::new(), ""),
        };
        if kind == "format" {
            let cols: Vec<String> = value
                .split(',')
                .map(|c| c.trim().to_ascii_lowercase())
                .collect();
            if in_styles {
                fontname_col = cols.iter().position(|c| c == "fontname");
            } else if in_events {
                text_col = cols.iter().position(|c| c == "text");
            }
            out.push_str(line);
            continue;
        }
        let prefix_len = body.find(':').map_or(0, |p| p + 1);
        let (prefix, fields) = body.split_at(prefix_len);
        let new_fields = if in_styles && kind == "style" {
            let col = fontname_col.unwrap_or(1);
            let mut parts: Vec<String> = fields.split(',').map(str::to_string).collect();
            match parts.get(col).and_then(|f| replace_font(f, fixes)) {
                Some(new) => {
                    parts[col] = new;
                    Some(parts.join(","))
                }
                None => None,
            }
        } else if in_events && (kind == "dialogue" || kind == "comment") {
            // The text is the last column and may itself contain commas.
            let col = text_col.unwrap_or(9);
            let mut parts: Vec<&str> = fields.splitn(col + 1, ',').collect();
            match parts.last().and_then(|t| rewrite_overrides(t, fixes)) {
                Some(new) if parts.len() == col + 1 => {
                    parts.pop();
                    Some(format!("{},{new}", parts.join(",")))
                }
                _ => None,
            }
        } else {
            None
        };
        match new_fields {
            Some(fields) => {
                changed = true;
                out.push_str(prefix);
                out.push_str(&fields);
                out.push_str(ending);
            }
            None => out.push_str(line),
        }
    }
    changed.then(|| out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| i.to_string()).collect()
    }

    #[test]
    fn finds_single_close_names_only() {
        let available = s(&[
            "Trebuchet MS",
            "Trebuchet MS Bold",
            "Arial",
            "Times New Roman",
        ]);
        assert_eq!(
            typo_fixes(&s(&["Trebuchet MS Bo9ld"]), &available),
            vec![("Trebuchet MS Bo9ld".into(), "Trebuchet MS Bold".into())]
        );
        // Swapped letters count as one edit.
        assert_eq!(
            typo_fixes(&s(&["Tiems New Roman"]), &available),
            vec![("Tiems New Roman".into(), "Times New Roman".into())]
        );
        // Two edits away, too short, or simply another font: left alone.
        assert!(typo_fixes(&s(&["Trebuchet MS Bo99ld"]), &available).is_empty());
        assert!(typo_fixes(&s(&["Arail"]), &available).is_empty());
        assert!(typo_fixes(&s(&["Comic Sans MS"]), &available).is_empty());
        // Two candidates equally close: ambiguous, no guess.
        let both = s(&["Font Alpha 1", "Font Alpha 3"]);
        assert!(typo_fixes(&s(&["Font Alpha 2"]), &both).is_empty());
    }

    #[test]
    fn rewrites_styles_and_fn_tags_only() {
        let ass = "[Script Info]\r\nTitle: Bo9ld test\r\n\r\n[V4+ Styles]\r\n\
Format: Name, Fontname, Fontsize, Bold\r\n\
Style: Sign,Trebuchet MS Bo9ld,40,0\r\n\
Style: Vert,@Trebuchet MS Bo9ld,40,0\r\n\
Style: Default,Arial,40,0\r\n\r\n[Events]\r\n\
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\fnTrebuchet MS Bo9ld\\b1}Hi, Trebuchet MS Bo9ld{\\fnArial}!\r\n";
        let fixes = vec![(
            "Trebuchet MS Bo9ld".to_string(),
            "Trebuchet MS Bold".to_string(),
        )];
        let out = String::from_utf8(rewrite_ass_fonts(ass.as_bytes(), &fixes).unwrap()).unwrap();
        assert!(out.contains("Style: Sign,Trebuchet MS Bold,40,0\r\n"));
        assert!(out.contains("Style: Vert,@Trebuchet MS Bold,40,0\r\n"));
        assert!(out.contains("Style: Default,Arial,40,0\r\n"));
        // Tags change, the spoken text and the script title do not.
        assert!(out.contains("{\\fnTrebuchet MS Bold\\b1}Hi, Trebuchet MS Bo9ld{\\fnArial}!\r\n"));
        assert!(out.contains("Title: Bo9ld test\r\n"));
        assert_eq!(out.len(), ass.len() - 3);
        // Nothing to fix: no rewrite.
        assert!(rewrite_ass_fonts(out.as_bytes(), &fixes).is_none());
    }
}

//! Keeps subtitles within the length of the video.
//!
//! Some Crunchyroll tracks contain a line whose end lies far behind the end of
//! the episode (e.g. 47 minutes in a 24-minute episode). Players then show the
//! wrong total length and keep running after the picture has ended.

/// Parses `H:MM:SS.cc`, `MM:SS.mmm` or `HH:MM:SS,mmm` into milliseconds.
fn parse_time(value: &str) -> Option<u64> {
    let value = value.trim();
    let (clock, fraction) = value.split_once(['.', ',']).unwrap_or((value, ""));
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut seconds = 0u64;
    for part in parts {
        seconds = seconds
            .checked_mul(60)?
            .checked_add(part.trim().parse().ok()?)?;
    }
    let mut millis = 0;
    if !fraction.is_empty() {
        let digits: String = fraction.chars().take(3).collect();
        millis = digits.parse::<u64>().ok()? * 10u64.pow(3 - digits.len() as u32);
    }
    seconds.checked_mul(1000)?.checked_add(millis)
}

fn ass_time(ms: u64) -> String {
    let cs = ms / 10;
    format!(
        "{}:{:02}:{:02}.{:02}",
        cs / 360_000,
        cs / 6000 % 60,
        cs / 100 % 60,
        cs % 100
    )
}

fn vtt_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Shortens lines that run past `limit_ms` and drops lines that start after it.
/// Returns the new file and the number of changed lines, or `None` if nothing
/// had to change (or the file is not readable as ASS/VTT text).
pub fn trim_subtitle(data: &[u8], format: &str, limit_ms: u64) -> Option<(Vec<u8>, usize)> {
    let text = std::str::from_utf8(data).ok()?;
    let (out, changed) = match format.trim().to_ascii_lowercase().as_str() {
        "ass" | "ssa" => trim_ass(text, limit_ms),
        "vtt" | "webvtt" => trim_vtt(text, limit_ms),
        _ => return None,
    };
    (changed > 0).then(|| (out.into_bytes(), changed))
}

fn trim_ass(text: &str, limit_ms: u64) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut changed = 0;
    let mut in_events = false;
    let (mut start_col, mut end_col) = (1, 2);
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_events = trimmed.eq_ignore_ascii_case("[events]");
        } else if let Some((kind, value)) = line.split_once(':').filter(|_| in_events) {
            if kind.trim().eq_ignore_ascii_case("format") {
                let col = |name: &str| {
                    value
                        .split(',')
                        .position(|c| c.trim().eq_ignore_ascii_case(name))
                };
                start_col = col("start").unwrap_or(1);
                end_col = col("end").unwrap_or(2);
            } else if kind.trim().eq_ignore_ascii_case("dialogue") {
                let mut fields: Vec<&str> = value.split(',').collect();
                let time = |col: usize| fields.get(col).and_then(|f| parse_time(f));
                if let (Some(start), Some(end)) = (time(start_col), time(end_col)) {
                    if start >= limit_ms {
                        changed += 1;
                        continue;
                    }
                    if end > limit_ms {
                        let new_end = ass_time(limit_ms);
                        fields[end_col] = &new_end;
                        out.push_str(kind);
                        out.push(':');
                        out.push_str(&fields.join(","));
                        changed += 1;
                        continue;
                    }
                }
            }
        }
        out.push_str(line);
    }
    (out, changed)
}

fn trim_vtt(text: &str, limit_ms: u64) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut changed = 0;
    // Set while skipping the text of a dropped cue, up to the next blank line.
    let mut dropping = false;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        if body.trim().is_empty() {
            dropping = false;
        }
        if dropping {
            continue;
        }
        if let Some((start, rest)) = body.split_once("-->") {
            let rest = rest.trim_start();
            let (end, settings) = rest.split_at(rest.find([' ', '\t']).unwrap_or(rest.len()));
            if let (Some(start_ms), Some(end_ms)) = (parse_time(start), parse_time(end)) {
                if start_ms >= limit_ms {
                    dropping = true;
                    changed += 1;
                    continue;
                }
                if end_ms > limit_ms {
                    out.push_str(&format!("{start}--> {}{settings}", vtt_time(limit_ms)));
                    out.push_str(&line[body.len()..]);
                    changed += 1;
                    continue;
                }
            }
        }
        out.push_str(line);
    }
    (out, changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: u64 = 1_420_001;

    #[test]
    fn shortens_ass_line_that_runs_past_the_video() {
        let ass = "[Script Info]\r\nTitle: Dialogue: 0,9:00:00.00,9:00:01.00\r\n\r\n[Events]\r\n\
            Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n\
            Dialogue: 0,0:23:36.24,0:23:39.96,Default,,0,0,0,,{\\pos(1,2)}One, two\r\n\
            Dialogue: 0,0:23:36.24,0:47:16.24,Default,,0,0,0,,{\\pos(1,2)}One, two\r\n\
            Dialogue: 0,0:30:00.00,0:30:01.00,Default,,0,0,0,,Never visible\r\n";
        let (new, changed) = trim_subtitle(ass.as_bytes(), "ass", LIMIT).unwrap();
        let expected = ass.replace("0:47:16.24", "0:23:40.00").replace(
            "Dialogue: 0,0:30:00.00,0:30:01.00,Default,,0,0,0,,Never visible\r\n",
            "",
        );
        assert_eq!(String::from_utf8(new).unwrap(), expected);
        assert_eq!(changed, 2);
    }

    #[test]
    fn shortens_vtt_cues_and_keeps_their_settings() {
        let vtt = "WEBVTT\n\n1\n23:36.240 --> 23:39.960 line:0\nfine\n\n\
            2\n00:23:36.240 --> 00:47:16.240 align:start line:0\ntoo long\n\n\
            00:30:00.000 --> 00:30:01.000\nnever\nvisible\n\nNOTE end\n";
        let (new, changed) = trim_subtitle(vtt.as_bytes(), "vtt", LIMIT).unwrap();
        assert_eq!(
            String::from_utf8(new).unwrap(),
            "WEBVTT\n\n1\n23:36.240 --> 23:39.960 line:0\nfine\n\n\
            2\n00:23:36.240 --> 00:23:40.001 align:start line:0\ntoo long\n\n\nNOTE end\n"
        );
        assert_eq!(changed, 2);
    }

    #[test]
    fn leaves_correct_and_unreadable_files_alone() {
        let ass = "[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n\
            Dialogue: 0,broken,0:50:00.00,Default,,0,0,0,,Hi\n";
        assert!(trim_subtitle(ass.as_bytes(), "ass", LIMIT).is_none());
        assert!(trim_subtitle(&[0xff, 0xfe, 0x00], "ass", LIMIT).is_none());
        assert!(trim_subtitle(b"anything", "ttml", LIMIT).is_none());
    }

    #[test]
    fn parses_times() {
        assert_eq!(parse_time("0:47:25.13"), Some(2_845_130));
        assert_eq!(parse_time("23:40.5"), Some(1_420_500));
        assert_eq!(parse_time("00:00:01,234"), Some(1_234));
        assert_eq!(parse_time("12"), None);
        assert_eq!(parse_time("a:b"), None);
    }
}

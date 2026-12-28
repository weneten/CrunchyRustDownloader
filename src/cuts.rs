//! Finds dubs that belong to a differently cut version of an episode.
//!
//! Every Crunchyroll dub has its own video. Usually all of them are cut the
//! same, so one picture fits every audio track. Where a version was cut
//! differently, its sound runs early or late from that point on.

use std::{path::Path, process::Stdio};

use tokio::process::Command;

/// Dubs of the same cut differ by less than this: encoders round their length,
/// and some end with the last picture, others with the last audio block.
pub const SAME_LENGTH_MS: u64 = 1000;

const SAMPLE_RATE: usize = 8000;
/// Samples per loudness value (20 ms).
const FRAME: usize = SAMPLE_RATE / 50;
const FRAMES_PER_SEC: usize = SAMPLE_RATE / FRAME;
const WINDOW: usize = 30 * FRAMES_PER_SEC;
const WINDOWS: usize = 16;
/// Mixing makes dialogue peaks of dubs differ slightly in time.
const IN_PLACE: usize = FRAMES_PER_SEC / 2;
const ELSEWHERE: usize = FRAMES_PER_SEC;
/// Music and effects are the same in every dub, only the voices differ.
const ALIKE: f32 = 0.5;
const CLEARLY_BETTER: f32 = 0.2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    /// The sound runs in step, e.g. only the credits at the end are longer.
    InStep,
    /// Parts of the sound are found at another time.
    Shifted,
    /// Too short or too different to tell.
    Unknown,
}

/// Compares the sound of two dubs. `None` if FFmpeg could not decode them.
pub async fn compare_files(ffmpeg: &Path, main: &Path, other: &Path) -> Option<Comparison> {
    let (main, other) = tokio::join!(loudness(ffmpeg, main), loudness(ffmpeg, other));
    let (main, other) = (main?, other?);
    tokio::task::spawn_blocking(move || compare(&main, &other))
        .await
        .ok()
}

/// Loudness (log scale) of the first audio track, one value per 20 ms.
async fn loudness(ffmpeg: &Path, media: &Path) -> Option<Vec<f32>> {
    let output = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(media)
        .args(["-map", "0:a:0", "-ac", "1", "-ar"])
        .arg(SAMPLE_RATE.to_string())
        .args(["-f", "s16le", "-"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if output.stdout.is_empty() {
        return None;
    }
    Some(
        output
            .stdout
            .chunks_exact(2 * FRAME)
            .map(|frame| {
                let sum: u32 = frame
                    .chunks_exact(2)
                    .map(|s| u32::from(i16::from_le_bytes([s[0], s[1]]).unsigned_abs()))
                    .sum();
                (sum as f32 / FRAME as f32).ln_1p()
            })
            .collect(),
    )
}

fn compare(main: &[f32], other: &[f32]) -> Comparison {
    let shorter = main.len().min(other.len());
    if shorter < 3 * WINDOW {
        return Comparison::Unknown;
    }
    // A shift is mostly about as long as the difference in length, but a version
    // can lack one scene and have another one longer.
    let reach = (main.len().abs_diff(other.len()) + 20 * FRAMES_PER_SEC).min(120 * FRAMES_PER_SEC);
    let mut in_step_until = None;
    let mut shifts: Vec<(usize, isize)> = Vec::new();
    for i in 0..WINDOWS {
        let start = (shorter - WINDOW) * i / (WINDOWS - 1);
        let Some(window) = Pattern::new(&main[start..start + WINDOW]) else {
            continue;
        };
        let (mut near, mut far) = (0f32, (0f32, 0isize));
        for at in start.saturating_sub(reach)..=(start + reach).min(other.len() - WINDOW) {
            let r = window.likeness(&other[at..at + WINDOW]);
            let distance = at.abs_diff(start);
            if distance <= IN_PLACE {
                near = near.max(r);
            } else if distance > ELSEWHERE && r > far.0 {
                far = (r, at as isize - start as isize);
            }
        }
        if far.0 >= ALIKE && far.0 >= near + CLEARLY_BETTER {
            shifts.push((i, far.1));
        } else if near >= ALIKE {
            in_step_until = Some(i);
        }
    }
    // A single match elsewhere can be repeated music.
    let confirmed = shifts.iter().enumerate().any(|(n, a)| {
        shifts[n + 1..]
            .iter()
            .any(|b| a.1.abs_diff(b.1) <= FRAMES_PER_SEC / 2)
    });
    if confirmed {
        return Comparison::Shifted;
    }
    // The start always fits, so what counts is that the sound still does near
    // the end.
    match in_step_until {
        Some(i) if i >= WINDOWS * 3 / 4 && !shifts.last().is_some_and(|s| s.0 > i) => {
            Comparison::InStep
        }
        _ => Comparison::Unknown,
    }
}

/// A stretch of loudness values, prepared for Pearson correlation.
struct Pattern {
    centered: Vec<f32>,
    norm: f32,
}

impl Pattern {
    /// `None` for silence or a steady tone, which look alike everywhere.
    fn new(values: &[f32]) -> Option<Self> {
        let mean = values.iter().sum::<f32>() / values.len() as f32;
        let centered: Vec<f32> = values.iter().map(|v| v - mean).collect();
        let norm = centered.iter().map(|v| v * v).sum::<f32>().sqrt();
        (norm > 0.05 * (values.len() as f32).sqrt()).then_some(Self { centered, norm })
    }

    fn likeness(&self, values: &[f32]) -> f32 {
        let mean = values.iter().sum::<f32>() / values.len() as f32;
        let (mut product, mut square) = (0f32, 0f32);
        for (a, b) in self.centered.iter().zip(values) {
            let b = b - mean;
            product += a * b;
            square += b * b;
        }
        if square <= f32::EPSILON {
            0.0
        } else {
            product / (self.norm * square.sqrt())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reproducible loudness that never repeats itself.
    fn sound(seconds: usize, mut seed: u64) -> Vec<f32> {
        let mut level = 5f32;
        (0..seconds * FRAMES_PER_SEC)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let step = ((seed >> 40) as f32 / (1u32 << 24) as f32) - 0.5;
                level = (level * 0.98 + 0.1 + step).clamp(0.0, 10.0);
                level
            })
            .collect()
    }

    /// The same sound with other voices over it.
    fn dub(main: &[f32], seed: u64) -> Vec<f32> {
        main.iter()
            .zip(sound(main.len() / FRAMES_PER_SEC, seed))
            .map(|(a, b)| a + 0.4 * b)
            .collect()
    }

    #[test]
    fn a_missing_scene_shifts_the_rest() {
        let main = sound(600, 1);
        let mut other = dub(&main, 2);
        other.drain(200 * FRAMES_PER_SEC..211 * FRAMES_PER_SEC);
        assert_eq!(compare(&main, &other), Comparison::Shifted);
        assert_eq!(compare(&other, &main), Comparison::Shifted);
    }

    #[test]
    fn a_shift_shortly_before_the_end_is_not_in_step() {
        let main = sound(600, 1);
        let mut other = dub(&main, 2);
        other.drain(545 * FRAMES_PER_SEC..550 * FRAMES_PER_SEC);
        assert_ne!(compare(&main, &other), Comparison::InStep);
    }

    #[test]
    fn longer_credits_keep_the_sound_in_step() {
        let main = sound(600, 1);
        let mut other = dub(&main, 2);
        other.extend(sound(12, 3));
        assert_eq!(compare(&main, &other), Comparison::InStep);
        assert_eq!(compare(&other, &main), Comparison::InStep);
    }

    #[test]
    fn unrelated_or_short_sound_is_unknown() {
        assert_eq!(compare(&sound(600, 1), &sound(590, 9)), Comparison::Unknown);
        assert_eq!(compare(&sound(20, 1), &sound(20, 1)), Comparison::Unknown);
        assert_eq!(
            compare(&vec![5.0; 30000], &vec![5.0; 29000]),
            Comparison::Unknown
        );
    }
}

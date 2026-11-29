use crate::{
    extract::{Anchor, Extraction, Input},
    packs,
    worker::{self, Error},
};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const WINDOW: u64 = 30;
const STEP: u64 = 28;

pub(crate) fn executable() -> Option<PathBuf> {
    let path = std::env::var_os("DEVATLAS_WHISPER_CLI")
        .map(PathBuf::from)
        .or_else(|| {
            ["/usr/lib/devatlas/whisper-cli", "/usr/bin/whisper-cli"]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| p.is_file())
        })?;
    (path.is_absolute() && path.is_file()).then_some(path)
}

pub(crate) fn append(
    data: &Path,
    input: &Input<'_>,
    coverage_seconds: u64,
    output: &mut Extraction,
) -> Result<(), Error> {
    let pack = packs::path(data, "whisper").ok_or(Error::Unavailable)?;
    let model = pack.join("ggml-tiny-q5_1.bin");
    let runtime = executable().ok_or(Error::Unavailable)?;
    let mut spoken = Vec::new();
    for offset in (0..coverage_seconds).step_by(STEP as usize) {
        let length = WINDOW.min(coverage_seconds - offset);
        let audio = crate::media::audio_window(input, offset, length)?;
        if quiet(&audio) {
            continue;
        }
        let stdin = worker::buffer(&audio).map_err(|_| Error::Decode)?;
        let args = [
            "-m",
            model.to_str().ok_or(Error::Unavailable)?,
            "-f",
            "-",
            "-ng",
            "-t",
            "2",
            "-p",
            "1",
            "-l",
            "en",
            "-nf",
            "-sns",
            "-of",
            "devatlas",
        ];
        let raw = worker::run_scoped(
            &runtime,
            args.iter().map(OsStr::new),
            stdin,
            48 * 1024,
            input
                .deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(14)),
            input.cancelled,
            [Some(&pack), None],
        )?;
        let lines = std::str::from_utf8(&raw).map_err(|_| Error::Decode)?;
        collect(lines, offset * 1000, (offset + length) * 1000, &mut spoken);
    }
    spoken.sort_by_key(|segment| (segment.start, segment.end));
    for phrase in spoken {
        output.push(
            &phrase.text,
            Anchor {
                kind: "media".into(),
                start_ms: phrase.start,
                end_ms: phrase.end,
                ..Anchor::default()
            },
        );
    }
    Ok(())
}

fn quiet(wav: &[u8]) -> bool {
    let Some(data) = wav
        .windows(4)
        .position(|w| w == b"data")
        .and_then(|i| wav.get(i + 8..))
    else {
        return true;
    };
    let mut count = 0;
    let mut energy = 0u64;
    for bytes in data.chunks_exact(2).step_by(16) {
        let sample = i16::from_le_bytes([bytes[0], bytes[1]]) as i64;
        energy += (sample * sample) as u64;
        count += 1;
    }
    count == 0 || energy / count < 64 * 64
}

struct Segment {
    start: u64,
    end: u64,
    text: String,
    folded: String,
}

fn collect(lines: &str, offset: u64, coverage_end: u64, segments: &mut Vec<Segment>) {
    for line in lines.lines() {
        let Some((times, text)) = line
            .trim_start()
            .strip_prefix('[')
            .and_then(|s| s.split_once(']'))
        else {
            continue;
        };
        let Some((start, end)) = times.split_once(" --> ") else {
            continue;
        };
        let Some((start, end)) = crate::media::timestamp(&start.replace('.', ","))
            .zip(crate::media::timestamp(&end.replace('.', ",")))
        else {
            continue;
        };
        let start = offset + start;
        let end = (offset + end).min(coverage_end);
        let text = text
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>();
        let folded: String = text
            .to_lowercase()
            .split_whitespace()
            .map(|s| s.trim_matches(|c: char| c.is_ascii_punctuation()))
            .collect::<Vec<_>>()
            .join(" ");
        if start >= end
            || folded.is_empty()
            || text.starts_with('[')
            || segments
                .iter()
                .any(|old| old.folded == folded && old.start <= end && start <= old.end)
        {
            continue;
        }
        segments.push(Segment {
            start,
            end,
            text,
            folded,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_windows_use_absolute_offsets_and_deduplicate() {
        let mut segments = Vec::new();
        collect(
            "[00:00:28.125 --> 00:00:30.000] Tensor failed.",
            0,
            30_000,
            &mut segments,
        );
        collect("[00:00:00.250 --> 00:00:02.000] tensor failed\n[00:00:04.100 --> 00:00:05.000] Reverted", 28_000, 58_000, &mut segments);
        assert_eq!(segments.len(), 2);
        assert_eq!((segments[1].start, segments[1].end), (32100, 33000));
    }
}

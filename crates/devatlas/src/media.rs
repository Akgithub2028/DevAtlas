use crate::{
    extract::{self, Anchor, Extraction, Input},
    worker::Error,
};
use serde::Deserialize;

const COVERAGE_SECONDS: u64 = 60;
const FRAME_LIMIT: usize = 6;

#[derive(Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<Stream>,
    format: Option<Format>,
}

#[derive(Deserialize)]
struct Stream {
    codec_name: Option<String>,
    codec_type: String,
}

#[derive(Deserialize)]
struct Format {
    duration: Option<String>,
    start_time: Option<String>,
}

fn ffprobe(input: &Input<'_>, fields: &[&str], limit: usize) -> Result<Vec<u8>, Error> {
    let mut args = vec![
        "-v",
        "error",
        "-max_alloc",
        "41943040",
        "-protocol_whitelist",
        "fd",
        "-probesize",
        "5000000",
        "-analyzeduration",
        "5000000",
    ];
    args.extend_from_slice(fields);
    args.extend(["-of", "json", "fd:"]);
    input.decode("/usr/bin/ffprobe", &args, None, limit)
}

fn ffmpeg(
    input: &Input<'_>,
    before: &[&str],
    after: &[&str],
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let mut args = vec![
        "-v",
        "error",
        "-nostdin",
        "-max_alloc",
        "41943040",
        "-threads",
        "1",
        "-max_pixels",
        "20000000",
        "-protocol_whitelist",
        "fd",
        "-probesize",
        "5000000",
        "-analyzeduration",
        "5000000",
    ];
    args.extend_from_slice(before);
    args.extend(["-i", "fd:"]);
    args.extend_from_slice(after);
    args.push("pipe:1");
    input.decode("/usr/bin/ffmpeg", &args, None, limit)
}

pub(crate) fn extract(
    input: &Input<'_>,
    kind: &str,
    data: &std::path::Path,
    window: Option<(u64, u64)>,
) -> Result<Extraction, Error> {
    let info = ffprobe(
        input,
        &[
            "-show_entries",
            "format=duration,start_time:stream=codec_name,codec_type",
        ],
        24 * 1024,
    )?;
    let probe: Probe = serde_json::from_slice(&info).map_err(|_| Error::Decode)?;
    let duration = probe
        .format
        .as_ref()
        .and_then(|f| seconds(f.duration.as_deref()?));
    let origin = probe
        .format
        .as_ref()
        .and_then(|f| seconds(f.start_time.as_deref()?))
        .unwrap_or(0.0);
    let (begin, end) = window.unwrap_or((0, COVERAGE_SECONDS * 1000));
    let end = duration.map_or(end, |value| end.min(millis(value)));
    if begin >= end {
        return Err(Error::Unavailable);
    }
    let length = end - begin;
    let mut result = Extraction::default();
    result.partial = begin > 0 || duration.is_none_or(|seconds| millis(seconds) > end);
    let codecs = probe
        .streams
        .iter()
        .filter_map(|s| s.codec_name.as_deref())
        .take(16)
        .collect::<Vec<_>>()
        .join(" ");
    if window.is_none() {
        result.push(
            &format!("{kind} {codecs}"),
            Anchor {
                kind: "media".into(),
                end_ms: duration.map_or(0, millis),
                ..Anchor::default()
            },
        );
    }

    let captioned = if probe.streams.iter().any(|s| s.codec_type == "subtitle") {
        match ffmpeg(
            input,
            &["-ss", &clock_arg(begin)],
            &[
                "-map",
                "0:s:0",
                "-t",
                &clock_arg(length),
                "-c:s",
                "srt",
                "-f",
                "srt",
            ],
            192 * 1024,
        ) {
            Ok(bytes) => {
                let before = result.chunks.len();
                append_captions(&bytes, begin, length, &mut result)?;
                result.chunks.len() > before
            }
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => {
                result.partial = true;
                false
            }
        }
    } else {
        false
    };
    let coverage = if captioned {
        "captions"
    } else if probe.streams.iter().any(|s| s.codec_type == "audio") {
        match crate::speech::append(data, input, begin, end, &mut result) {
            Ok(()) => "asr",
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => {
                result.partial = true;
                "gap"
            }
        }
    } else {
        "no_audio"
    };
    result.push(
        "Media analysis interval",
        Anchor {
            kind: "media_coverage".into(),
            start_ms: begin,
            end_ms: end,
            speech_coverage: coverage.into(),
            ..Anchor::default()
        },
    );
    if kind == "video" {
        match keyframes(input, data, origin, (begin, end), &mut result) {
            Ok(()) => {}
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => result.partial = true,
        }
    }
    Ok(result)
}

pub(crate) fn audio_window(input: &Input<'_>, offset: u64, length: u64) -> Result<Vec<u8>, Error> {
    ffmpeg(
        input,
        &["-ss", &clock_arg(offset)],
        &[
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-t",
            &clock_arg(length),
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
        ],
        1_000_000,
    )
}

fn clock_arg(milliseconds: u64) -> String {
    format!("{}.{:03}", milliseconds / 1000, milliseconds % 1000)
}

fn seconds(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && n.abs() < 100_000_000.0)
}

fn millis(seconds: f64) -> u64 {
    (seconds * 1000.0).round() as u64
}

fn keyframes(
    input: &Input<'_>,
    data: &std::path::Path,
    origin: f64,
    window: (u64, u64),
    output: &mut Extraction,
) -> Result<(), Error> {
    let frames = ffprobe(
        input,
        &[
            "-threads",
            "1",
            "-select_streams",
            "v:0",
            "-skip_frame",
            "nokey",
            "-read_intervals",
            &format!(
                "{}%+{}",
                clock_arg(window.0),
                clock_arg(window.1 - window.0)
            ),
            "-show_entries",
            "frame=best_effort_timestamp_time",
        ],
        96 * 1024,
    )?;
    let frames: serde_json::Value = serde_json::from_slice(&frames).map_err(|_| Error::Decode)?;
    let stamps = frames["frames"]
        .as_array()
        .ok_or(Error::Decode)?
        .iter()
        .filter_map(|frame| {
            seconds(frame["best_effort_timestamp_time"].as_str()?)
                .map(|time| (time - origin).max(0.0))
        });
    let mut sampled = 0;
    let mut next = window.0 as f64 / 1000.0;
    for stamp in stamps {
        if stamp < next {
            continue;
        }
        if sampled == FRAME_LIMIT || millis(stamp) >= window.1 {
            break;
        }
        sampled += 1;
        next = stamp + 10.0;
        let position = format!("{stamp:.6}");
        let image = ffmpeg(
            input,
            &["-ss", &position],
            &[
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-vf",
                "scale=1024:1024:force_original_aspect_ratio=decrease",
                "-frames:v",
                "1",
                "-threads",
                "1",
                "-f",
                "image2pipe",
                "-c:v",
                "png",
            ],
            4 * 1024 * 1024,
        )?;
        extract::ocr(
            input,
            &image,
            data,
            Anchor {
                kind: "media".into(),
                start_ms: millis(stamp),
                end_ms: millis(stamp),
                ..Anchor::default()
            },
            output,
        )?;
    }
    Ok(())
}

fn append_captions(
    bytes: &[u8],
    offset: u64,
    limit: u64,
    output: &mut Extraction,
) -> Result<(), Error> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| Error::Decode)?
        .replace("\r\n", "\n");
    let markup =
        regex::Regex::new(r"<[^>\n]{1,128}>|\{\\[^}\n]{1,128}\}").expect("valid subtitle regex");
    for cue in text.split("\n\n") {
        let mut lines = cue.lines();
        let Some(times) = lines.nth(1) else { continue };
        let Some((start, end)) = times.split_once(" --> ") else {
            continue;
        };
        let Some((start, end)) = timestamp(start).zip(timestamp(end)) else {
            continue;
        };
        if end <= start || start >= limit {
            continue;
        }
        let text = lines.collect::<Vec<_>>().join("\n");
        output.push(
            &markup.replace_all(&text, ""),
            Anchor {
                kind: "media".into(),
                start_ms: offset + start,
                end_ms: offset + end.min(limit),
                ..Anchor::default()
            },
        );
    }
    Ok(())
}

pub(crate) fn timestamp(text: &str) -> Option<u64> {
    let (h, rest) = text.split_once(':')?;
    let (m, rest) = rest.split_once(':')?;
    let (s, ms) = rest.split_once(',')?;
    let [h, m, s, ms] = [h, m, s, ms].map(str::parse::<u64>);
    let (h, m, s, ms) = (h.ok()?, m.ok()?, s.ok()?, ms.ok()?);
    (h <= 24 && m < 60 && s < 60 && ms < 1000).then(|| ((h * 60 + m) * 60 + s) * 1000 + ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captions_preserve_time_and_drop_markup() {
        let mut output = Extraction::default();
        append_captions(
            b"1\r\n00:00:02,250 --> 00:00:04,500\r\n<i>kernel timed out</i>\r\n",
            0,
            COVERAGE_SECONDS * 1000,
            &mut output,
        )
        .unwrap();
        let (text, anchor) = &output.chunks[0];
        assert_eq!(text, "kernel timed out");
        assert_eq!((anchor.start_ms, anchor.end_ms), (2250, 4500));
    }
}

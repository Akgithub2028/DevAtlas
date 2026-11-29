use crate::worker::{self, Error};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::Seek,
    path::Path,
    time::{Duration, Instant},
};

pub const BODY_LIMIT: usize = 80 * 1024;
const PAGE_LIMIT: u32 = 24;
const SCAN_LIMIT: usize = 4;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Anchor {
    pub kind: String,
    pub page: u32,
    pub cell: String,
    pub index: u32,
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub bbox: [u32; 4],
    pub confidence: u32,
    pub symbol: String,
    pub oid: String,
    pub speech_coverage: String,
}

#[derive(Default)]
pub(crate) struct Extraction {
    pub chunks: Vec<(String, Anchor)>,
    pub partial: bool,
    bytes: usize,
}

impl Extraction {
    pub fn push(&mut self, text: &str, anchor: Anchor) {
        let text = text.trim_matches(['\0', '\n', '\r', '\x0c']);
        if text.trim().is_empty() {
            return;
        }
        let cap = (BODY_LIMIT - self.bytes).saturating_sub(1).min(text.len());
        let end = text.floor_char_boundary(cap);
        self.partial |= end < text.len();
        if end > 0 {
            self.bytes += end + 1;
            self.chunks.push((text[..end].to_owned(), anchor));
        }
    }
}

pub(crate) struct Input<'a> {
    pub file: &'a File,
    pub deadline: Instant,
    pub cancelled: &'a dyn Fn() -> bool,
}

impl Input<'_> {
    pub fn decode(
        &self,
        executable: &'static str,
        args: &[&str],
        replacement: Option<File>,
        limit: usize,
    ) -> Result<Vec<u8>, Error> {
        let input = match replacement {
            Some(input) => input,
            None => {
                let mut input = self.file.try_clone().map_err(|_| Error::Decode)?;
                input.rewind().map_err(|_| Error::Decode)?;
                input
            }
        };
        worker::run(
            executable,
            args,
            input,
            limit,
            self.deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(8)),
            self.cancelled,
        )
    }
}

pub(crate) fn supported(kind: &str, path: &Path) -> bool {
    match kind {
        "code" => crate::code::supported(path),
        "config" => crate::config_keys::supported(path),
        "pdf" | "audio" | "video" | "notebook" => true,
        "image" => path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp"
            )
        }),
        _ => false,
    }
}

pub(crate) fn run(
    kind: &str,
    input: &Input<'_>,
    notebook_outputs: bool,
    path: &Path,
    data: &Path,
) -> Result<Extraction, Error> {
    match kind {
        "pdf" => pdf(input, data),
        "code" => crate::code::extract(path, input),
        "config" => crate::config_keys::extract(path, input),
        "notebook" => crate::notebook::extract(input, notebook_outputs),
        "audio" | "video" => crate::media::extract(input, kind, data, None),
        "image" => {
            let mut output = Extraction::default();
            let image = input.decode(
                "/usr/bin/ffmpeg",
                &[
                    "-nostdin",
                    "-v",
                    "error",
                    "-max_alloc",
                    "41943040",
                    "-threads",
                    "1",
                    "-max_pixels",
                    "20000000",
                    "-protocol_whitelist",
                    "fd",
                    "-i",
                    "fd:",
                    "-map",
                    "0:v:0",
                    "-an",
                    "-sn",
                    "-vf",
                    "scale=1600:1600:force_original_aspect_ratio=decrease",
                    "-frames:v",
                    "1",
                    "-threads",
                    "1",
                    "-f",
                    "image2pipe",
                    "-c:v",
                    "png",
                    "pipe:1",
                ],
                None,
                8 * 1024 * 1024,
            )?;
            ocr(
                input,
                &image,
                data,
                Anchor {
                    kind: "image".into(),
                    ..Anchor::default()
                },
                &mut output,
            )?;
            Ok(output)
        }
        _ => Err(Error::Unavailable),
    }
}

fn pdf(input: &Input<'_>, data: &Path) -> Result<Extraction, Error> {
    let info = input.decode("/usr/bin/pdfinfo", &["-"], None, 32 * 1024)?;
    let info = std::str::from_utf8(&info).map_err(|_| Error::Decode)?;
    let pages: u32 = info
        .lines()
        .find_map(|line| {
            line.strip_prefix("Pages:")
                .and_then(|count| count.trim().parse().ok())
        })
        .filter(|n| *n > 0)
        .ok_or(Error::Decode)?;
    let last_page = pages.min(PAGE_LIMIT).to_string();
    let text = input.decode(
        "/usr/bin/pdftotext",
        &["-enc", "UTF-8", "-q", "-f", "1", "-l", &last_page, "-", "-"],
        None,
        384 * 1024,
    )?;
    let text = std::str::from_utf8(&text).map_err(|_| Error::Decode)?;
    let mut output = Extraction {
        partial: pages > PAGE_LIMIT,
        ..Extraction::default()
    };
    let mut scans = 0;
    for (index, content) in text
        .split_terminator('\x0c')
        .enumerate()
        .take(PAGE_LIMIT as usize)
    {
        let anchor = Anchor {
            kind: "pdf_page".into(),
            page: index as u32 + 1,
            ..Anchor::default()
        };
        if content.trim().is_empty() {
            if scans >= SCAN_LIMIT {
                output.partial = true;
                continue;
            }
            scans += 1;
            let page = anchor.page.to_string();
            let result = input
                .decode(
                    "/usr/bin/pdftoppm",
                    &[
                        "-f",
                        &page,
                        "-l",
                        &page,
                        "-scale-to",
                        "1600",
                        "-singlefile",
                        "-png",
                        "-q",
                        "-",
                    ],
                    None,
                    8 * 1024 * 1024,
                )
                .and_then(|image| ocr(input, &image, data, anchor, &mut output));
            if matches!(result, Err(Error::Cancelled)) {
                return Err(Error::Cancelled);
            }
            output.partial |= result.is_err();
        } else {
            output.push(content, anchor);
        }
    }
    Ok(output)
}

pub(crate) fn ocr_runtime() -> Option<std::path::PathBuf> {
    let path = std::path::PathBuf::from(std::env::var_os("DEVATLAS_TESSERACT_RUNTIME")?);
    (path.is_absolute() && path.join("bin/tesseract").is_file()).then_some(path)
}

pub(crate) fn ocr(
    input: &Input<'_>,
    image: &[u8],
    data: &Path,
    anchor: Anchor,
    output: &mut Extraction,
) -> Result<(), Error> {
    let image = worker::buffer(image).map_err(|_| Error::Decode)?;
    let runtime = ocr_runtime();
    let executable = runtime.as_ref().map_or_else(
        || Path::new("/usr/bin/tesseract").to_owned(),
        |path| path.join("bin/tesseract"),
    );
    let pack = crate::packs::path(data, "ocr");
    if runtime.is_some() && pack.is_none() {
        return Err(Error::Unavailable);
    }
    let mut args: Vec<&std::ffi::OsStr> = ["stdin", "stdout", "-l", "eng", "--psm", "11"]
        .into_iter()
        .map(std::ffi::OsStr::new)
        .collect();
    if let Some(path) = &pack {
        args.extend([std::ffi::OsStr::new("--tessdata-dir"), path.as_os_str()]);
    }
    args.extend(
        ["-c", "tessedit_create_tsv=1"]
            .into_iter()
            .map(std::ffi::OsStr::new),
    );
    let tsv = worker::run_scoped(
        &executable,
        args,
        image,
        256 * 1024,
        input
            .deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(8)),
        input.cancelled,
        [runtime.as_deref(), pack.as_deref()],
    )?;
    let tsv = std::str::from_utf8(&tsv).map_err(|_| Error::Decode)?;
    let mut previous = None;
    let mut words = String::new();
    let mut bounds = [u32::MAX, u32::MAX, 0, 0];
    let mut score = (0u32, 0u32);
    let emit = |out: &mut Extraction, text: &str, bounds: [u32; 4], score: (u32, u32)| {
        if let Some(confidence) = score.0.checked_div(score.1) {
            let mut loc = anchor.clone();
            let [x, y, right, bottom] = bounds;
            loc.bbox = [x, y, right - x, bottom - y];
            loc.confidence = confidence;
            out.push(text, loc);
        }
    };
    for row in tsv.lines().skip(1) {
        let fields: Vec<_> = row.splitn(12, '\t').collect();
        if fields.len() != 12 || fields[0] != "5" || fields[11].trim().is_empty() {
            continue;
        }
        let values = fields[6..10]
            .iter()
            .map(|s| s.parse::<u32>())
            .collect::<Result<Vec<_>, _>>();
        let Ok(rect) = values else { continue };
        let key = [fields[1], fields[2], fields[3], fields[4]];
        if previous != Some(key) {
            emit(output, &words, bounds, score);
            words.clear();
            bounds = [u32::MAX, u32::MAX, 0, 0];
            score = (0, 0);
            previous = Some(key);
        }
        bounds[0] = bounds[0].min(rect[0]);
        bounds[1] = bounds[1].min(rect[1]);
        bounds[2] = bounds[2].max(rect[0].saturating_add(rect[2]));
        bounds[3] = bounds[3].max(rect[1].saturating_add(rect[3]));
        score.0 += fields[10].parse::<f32>().unwrap_or(0.0).clamp(0.0, 100.0) as u32;
        score.1 += 1;
        if !words.is_empty() {
            words.push(' ');
        }
        words.push_str(fields[11]);
    }
    emit(output, &words, bounds, score);
    Ok(())
}

use crate::{
    packs,
    worker::{self, Error},
};
use serde::Deserialize;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

const WORKER: &str = include_str!("../../../models/encode.py");

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Space {
    Text,
    Clip,
}

impl Space {
    pub fn pack(self) -> &'static str {
        match self {
            Self::Text => "minilm",
            Self::Clip => "clip",
        }
    }

    pub fn dims(self) -> usize {
        match self {
            Self::Text => 384,
            Self::Clip => 512,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Output {
    pub vectors: Vec<Vec<f32>>,
    pub truncated: Vec<bool>,
}

pub(crate) fn runtime(data: &Path) -> Option<PathBuf> {
    let path = std::env::var_os("DEVATLAS_ONNX_RUNTIME")
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("cpu-runtime"));
    if path.is_absolute() && path.join("onnxruntime").is_dir() && path.join("tokenizers").is_dir() {
        Some(path)
    } else {
        None
    }
}

pub(crate) fn fingerprint(data: &Path, space: Space) -> Option<i64> {
    runtime(data)?;
    packs::fingerprint(data, space.pack()).map(|stamp| stamp ^ 0x4d32_0000_0000_0001)
}

pub(crate) fn text(
    data: &Path,
    space: Space,
    texts: &[String],
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<Output, Error> {
    let payload = serde_json::to_vec(texts).map_err(|_| Error::Decode)?;
    let role = if space == Space::Text {
        "minilm"
    } else {
        "clip-text"
    };
    let out = run(data, space, role, &payload, texts.len(), timeout, cancelled)?;
    Ok(out)
}

pub(crate) fn image(
    data: &Path,
    pixels: &[u8],
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<Output, Error> {
    run(
        data,
        Space::Clip,
        "clip-image",
        pixels,
        1,
        timeout,
        cancelled,
    )
}

fn run(
    data: &Path,
    space: Space,
    role: &str,
    payload: &[u8],
    count: usize,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<Output, Error> {
    let runtime = runtime(data).ok_or(Error::Unavailable)?;
    let pack = packs::path(data, space.pack()).ok_or(Error::Unavailable)?;
    let input = worker::buffer(payload).map_err(|_| Error::Decode)?;
    let args = [
        OsStr::new("-I"),
        OsStr::new("-B"),
        OsStr::new("-c"),
        OsStr::new(WORKER),
        OsStr::new(role),
        pack.as_os_str(),
        runtime.as_os_str(),
    ];
    let output = worker::run_scoped(
        Path::new("/usr/bin/python3"),
        args,
        input,
        384 * 1024,
        timeout,
        cancelled,
        [Some(&runtime), Some(&pack)],
    )?;
    let output: Output = serde_json::from_slice(&output).map_err(|_| Error::Decode)?;
    if output.vectors.len() != count
        || output.truncated.len() != count
        || output.vectors.iter().any(|v| {
            v.len() != space.dims()
                || v.iter().any(|n| !n.is_finite())
                || (v.iter().map(|n| n * n).sum::<f32>() - 1.0).abs() > 0.01
        })
    {
        return Err(Error::Decode);
    }
    Ok(output)
}

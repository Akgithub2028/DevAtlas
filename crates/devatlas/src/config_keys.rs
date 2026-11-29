use crate::{
    catalog::TEXT_LIMIT,
    extract::{Anchor, Extraction, Input},
    linux,
    worker::Error,
};
use regex::Regex;
use std::{path::Path, sync::OnceLock};

pub(crate) fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "json" | "toml" | "yaml" | "yml" | "ini"
            )
        })
}

pub(crate) fn extract(path: &Path, input: &Input<'_>) -> Result<Extraction, Error> {
    let bytes = linux::read_bounded(input.file, TEXT_LIMIT).map_err(|_| Error::Decode)?;
    if bytes.len() > TEXT_LIMIT {
        return Err(Error::OutputLimit);
    }
    let source = std::str::from_utf8(&bytes).map_err(|_| Error::Decode)?;
    if source.contains('\0') || source.contains("PRIVATE KEY-----") {
        return Err(Error::Unavailable);
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    static JSON: OnceLock<Regex> = OnceLock::new();
    static ASSIGN: OnceLock<Regex> = OnceLock::new();
    static YAML: OnceLock<Regex> = OnceLock::new();
    let regex = match ext.as_str() {
        "json" => JSON.get_or_init(|| Regex::new(r#""((?:[^"\\]|\\.)*)"[\t ]*:"#).unwrap()),
        "toml" | "ini" => {
            ASSIGN.get_or_init(|| Regex::new(r#"^\s*([A-Za-z0-9_.-]+|"[^"]+")\s*="#).unwrap())
        }
        _ => {
            YAML.get_or_init(|| Regex::new(r#"^\s*([A-Za-z0-9_.-]+|"[^"]+"|'[^']+')\s*:"#).unwrap())
        }
    };
    let mut output = Extraction::default();
    if ext == "json" && serde_json::from_str::<serde_json::Value>(source).is_err() {
        output.partial = true;
        return Ok(output);
    }
    for (line, body) in source.lines().enumerate() {
        if (input.cancelled)() {
            return Err(Error::Cancelled);
        }
        for key in regex
            .captures_iter(body)
            .filter_map(|capture| capture.get(1))
        {
            let name = key.as_str().trim_matches(['"', '\'']);
            if name.len() > 160 || output.chunks.len() >= 384 {
                output.partial = true;
                continue;
            }
            output.push(
                name,
                Anchor {
                    kind: "config_key".into(),
                    symbol: name.into(),
                    line: line as u32 + 1,
                    column: key.start() as u32 + 1,
                    end_line: line as u32 + 1,
                    end_column: key.end() as u32 + 1,
                    ..Anchor::default()
                },
            );
        }
    }
    Ok(output)
}

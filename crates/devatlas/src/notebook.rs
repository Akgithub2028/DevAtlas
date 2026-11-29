use crate::{
    extract::{Anchor, Extraction, Input},
    linux,
    worker::Error,
};
use serde::Deserialize;

const NOTEBOOK_LIMIT: usize = 4 * 1024 * 1024;
const CELL_LIMIT: usize = 512;

#[derive(Deserialize)]
#[serde(untagged)]
enum Text {
    String(String),
    Lines(Vec<String>),
}

impl Text {
    fn join(self) -> String {
        match self {
            Self::String(text) => text,
            Self::Lines(lines) => lines.concat(),
        }
    }
}

#[derive(Deserialize)]
struct Notebook {
    nbformat: u32,
    cells: Vec<Cell>,
}

#[derive(Deserialize)]
struct Cell {
    cell_type: String,
    id: Option<String>,
    source: Text,
    #[serde(default)]
    outputs: Vec<Output>,
}

#[derive(Deserialize)]
struct Output {
    output_type: String,
    text: Option<Text>,
    data: Option<OutputData>,
}

#[derive(Deserialize)]
struct OutputData {
    #[serde(rename = "text/plain")]
    plain: Option<Text>,
}

pub(crate) fn extract(input: &Input<'_>, include_outputs: bool) -> Result<Extraction, Error> {
    let bytes = linux::read_bounded(input.file, NOTEBOOK_LIMIT).map_err(|_| Error::Decode)?;
    if bytes.len() > NOTEBOOK_LIMIT {
        return Err(Error::OutputLimit);
    }
    let notebook: Notebook = serde_json::from_slice(&bytes).map_err(|_| Error::Decode)?;
    if notebook.nbformat != 4 {
        return Err(Error::Unavailable);
    }
    let mut output = Extraction::default();
    output.partial = notebook.cells.len() > CELL_LIMIT;
    let mut used = std::collections::HashSet::new();
    for (index, cell) in notebook.cells.into_iter().enumerate().take(CELL_LIMIT) {
        if !matches!(cell.cell_type.as_str(), "code" | "markdown") {
            continue;
        }
        if (input.cancelled)() {
            return Err(Error::Cancelled);
        }
        let source = cell.source.join();
        let id = cell
            .id
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 64
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    && used.insert(value.clone())
            })
            .unwrap_or_else(|| {
                let digest = linux::hex(&linux::digest(source.as_bytes())[..6]);
                format!("legacy:{index}:{digest}")
            });
        let anchor = Anchor {
            kind: "notebook_cell".into(),
            cell: id,
            index: index as u32 + 1,
            ..Anchor::default()
        };
        output.push(&source, anchor.clone());
        if include_outputs && cell.cell_type == "code" {
            for item in cell.outputs.into_iter().take(16) {
                let text = match item.output_type.as_str() {
                    "stream" => item.text,
                    "display_data" | "execute_result" => item.data.and_then(|data| data.plain),
                    _ => None,
                };
                if let Some(text) = text {
                    let text: String = text
                        .join()
                        .chars()
                        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
                        .take(4096)
                        .collect();
                    if !text.contains("PRIVATE KEY-----") {
                        output.push(&text, anchor.clone());
                    }
                }
            }
        }
    }
    Ok(output)
}

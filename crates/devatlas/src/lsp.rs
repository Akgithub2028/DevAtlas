use crate::{
    catalog::{Storage, TEXT_LIMIT},
    extract::{Anchor, Extraction},
    ipc::Request,
    linux,
    search::{self, Failure, Result},
    sqlite::{
        Db,
        Value::{Blob, Int, Text},
    },
};
use serde::Deserialize;
use std::fs::File;

pub(crate) const LIMIT: usize = 128 * 1024;
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS lsp_metadata(
    file INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    rev INTEGER NOT NULL, body BLOB NOT NULL
);
CREATE TRIGGER IF NOT EXISTS expire_lsp AFTER UPDATE OF rev ON files
WHEN old.rev<>new.rev BEGIN
  DELETE FROM lsp_metadata WHERE file=new.id;
END;
";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DocumentSymbol {
    name: String,
    range: Range,
    selection_range: Range,
    #[serde(default)]
    children: Vec<DocumentSymbol>,
}

#[derive(Deserialize)]
struct Range {
    start: Position,
    end: Position,
}

#[derive(Deserialize)]
struct Position {
    line: usize,
    character: usize,
}

pub(crate) fn import(storage: &Storage, db: &Db, request: &Request) -> Result<()> {
    let hit = search::inspect(storage, request)?
        .hits
        .into_iter()
        .next()
        .filter(|hit| hit.kind == "code")
        .ok_or(Failure("invalid_request", "choose an approved source file"))?;
    let id = hit
        .id
        .split('.')
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or(Failure("stale_revision", "source identity is unavailable"))?;
    if db.scalar(
        "SELECT EXISTS(SELECT 1 FROM enrichments WHERE id=?1 AND rev=?2)",
        &[Int(id), Int(hit.revision as i64)],
    )? == 0
    {
        return Err(Failure("unsupported", "source format has no symbol parser"));
    }
    if !storage.room(1_000_000) {
        return Err(Failure(
            "quota_exceeded",
            "symbol metadata is paused for disk quota",
        ));
    }
    let symbols = parse(&request.payload).ok_or(Failure(
        "invalid_request",
        "expected a bounded LSP DocumentSymbol array",
    ))?;
    if symbols.is_empty() {
        return Err(Failure("invalid_request", "symbol response is empty"));
    }
    db.transaction(|| {
        db.run(
            "INSERT INTO lsp_metadata SELECT f.id,f.rev,?3 FROM files f JOIN roots r ON r.id=f.root
             WHERE f.id=?1 AND f.rev=?2 AND f.root=?4 AND r.coverage!='revoked'
             ON CONFLICT(file) DO UPDATE SET rev=excluded.rev,body=excluded.body",
            &[
                Int(id),
                Int(hit.revision as i64),
                Blob(&request.payload),
                Text(&hit.root),
            ],
        )?;
        db.run(
            "UPDATE enrichments SET state='queued', generation=generation+1, body='', anchors='[]'
            WHERE id=?1 AND rev=?2",
            &[Int(id), Int(hit.revision as i64)],
        )?;
        db.run("INSERT INTO changes(file_id) VALUES(?1)", &[Int(id)])
    })?;
    Ok(())
}

fn parse(payload: &[u8]) -> Option<Vec<DocumentSymbol>> {
    if payload.is_empty() || payload.len() > LIMIT {
        return None;
    }
    serde_json::from_slice(payload).ok()
}

pub(crate) fn append(file: &File, payload: &[u8], output: &mut Extraction) {
    let Some(symbols) = parse(payload) else {
        return;
    };
    let Ok(bytes) = linux::read_bounded(file, TEXT_LIMIT) else {
        return;
    };
    if bytes.len() > TEXT_LIMIT {
        return;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return;
    };
    let lines: Vec<_> = text.lines().collect();
    let mut queue: Vec<_> = symbols.iter().collect();
    for _ in 0..512 {
        let Some(symbol) = queue.pop() else {
            break;
        };
        queue.extend(symbol.children.iter());
        let at = &symbol.selection_range.start;
        let end = &symbol.range.end;
        if symbol.name.len() > 200
            || symbol.name.is_empty()
            || symbol.name.chars().any(char::is_control)
            || at.line < symbol.range.start.line
            || end.line < at.line
        {
            continue;
        }
        let Some(line) = lines.get(at.line) else {
            continue;
        };
        let Some(column) = utf16_offset(line, at.character) else {
            continue;
        };
        let Some(end_column) = lines
            .get(end.line)
            .and_then(|line| utf16_offset(line, end.character))
        else {
            continue;
        };
        if !line
            .get(column..)
            .is_some_and(|tail| tail.starts_with(&symbol.name))
        {
            continue;
        }
        if output.chunks.iter().any(|(_, a)| {
            a.kind == "symbol" && a.symbol == symbol.name && a.line as usize == at.line + 1
        }) {
            continue;
        }
        output.push(
            line.trim(),
            Anchor {
                kind: "symbol".into(),
                symbol: symbol.name.clone(),
                line: (at.line + 1) as u32,
                column: (column + 1) as u32,
                end_line: (end.line + 1) as u32,
                end_column: (end_column + 1) as u32,
                ..Anchor::default()
            },
        );
    }
}

fn utf16_offset(text: &str, offset: usize) -> Option<usize> {
    let mut consumed = 0;
    for (index, ch) in text.char_indices() {
        if consumed == offset {
            return Some(index);
        }
        consumed += ch.len_utf16();
    }
    (consumed == offset).then_some(text.len())
}

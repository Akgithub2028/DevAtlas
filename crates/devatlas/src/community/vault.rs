use super::{store, tools};
use crate::{catalog, ipc::Locations, linux};
use serde::Serialize;
use std::{ffi::OsString, fs, io, path::PathBuf, process::Command};

const SQLCIPHER: &str = "/usr/bin/sqlcipher";
const SECRET_TOOL: &str = "/usr/bin/secret-tool";

pub(super) fn secret_tool() -> PathBuf {
    if let Ok(executable) = std::env::current_exe() {
        if let Some(bin) = executable.parent() {
            let adjacent = bin.join("secret-tool");
            if adjacent.is_file() {
                return adjacent;
            }
        }
    }
    tools::program(SECRET_TOOL)
}

fn sqlcipher() -> PathBuf {
    if let Ok(executable) = std::env::current_exe() {
        if let Some(prefix) = executable.parent().and_then(std::path::Path::parent) {
            let bundled = prefix.join("lib/devatlas/sqlcipher");
            if bundled.is_file() {
                return bundled;
            }
        }
    }
    tools::program(SQLCIPHER)
}
const RETENTION_MS: i64 = 7 * 24 * 3600 * 1000;
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS captures(id TEXT PRIMARY KEY,root TEXT NOT NULL,kind TEXT NOT NULL,
    cwd TEXT NOT NULL,utc_ms INTEGER NOT NULL,source TEXT NOT NULL,payload BLOB NOT NULL);
CREATE VIRTUAL TABLE IF NOT EXISTS capture_text USING fts5(id UNINDEXED,body);
CREATE TRIGGER IF NOT EXISTS capture_removed AFTER DELETE ON captures BEGIN
    DELETE FROM capture_text WHERE id=old.id;
END;
";
pub(super) const TEXT_LIMIT: usize = 64 * 1024;
const IMAGE_LIMIT: usize = 2 * 1024 * 1024;

fn locked_path(locations: &Locations) -> PathBuf {
    locations.runtime.join("vault.unlocked")
}

pub(super) fn unlocked(locations: &Locations) -> bool {
    locked_path(locations).is_file()
}

fn id(locations: &Locations, create: bool) -> io::Result<String> {
    let path = locations.data.join("vault-id");
    match fs::read_to_string(&path) {
        Ok(id) if store::id(&id) => Ok(id),
        Err(err) if err.kind() == io::ErrorKind::NotFound && create => {
            let id = catalog::random_id()?;
            fs::write(path, &id)?;
            Ok(id)
        }
        _ => Err(store::error("vault identity is missing or invalid")),
    }
}

fn secret(id: &str, create: bool) -> io::Result<String> {
    let output = tools::bounded(
        Command::new(secret_tool()).args([
            "lookup",
            "application",
            "io.github.devatlas.DevAtlas",
            "vault",
            id,
        ]),
        30,
        96,
    )?;
    if output.status.success() {
        let value = std::str::from_utf8(&output.bytes)
            .unwrap_or_default()
            .trim();
        if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(value.into());
        }
    }
    if !create {
        return Err(store::error("vault key is unavailable from Secret Service"));
    }
    let value = format!("{}{}", catalog::random_id()?, catalog::random_id()?);
    let result = tools::exchange(
        Command::new(secret_tool()).args([
            "store",
            "--label=DevAtlas capture vault",
            "application",
            "io.github.devatlas.DevAtlas",
            "vault",
            id,
        ]),
        45,
        96,
        Some(value.as_bytes().to_vec()),
    )?;
    if !result.status.success() {
        return Err(store::error("Secret Service could not store the vault key"));
    }
    Ok(value)
}

fn sql(locations: &Locations, key: &str, body: &str, maximum_output: usize) -> io::Result<String> {
    let path = locations.data.join("capture.sqlcipher");
    let script = format!(
        ".bail on\n.timeout 3000\nPRAGMA key = \"x'{key}'\";\nPRAGMA cipher_memory_security=ON;\n        PRAGMA temp_store=MEMORY;\nPRAGMA secure_delete=ON;\n        PRAGMA max_page_count=8192;\nPRAGMA cipher_version;\n{body}\n"
    );
    let output = tools::exchange(
        Command::new(sqlcipher())
            .arg("-batch")
            .arg("-init")
            .arg("/dev/null")
            .arg(path),
        8,
        maximum_output + 256,
        Some(script.into_bytes()),
    )?;
    let data =
        String::from_utf8(output.bytes).map_err(|_| store::error("invalid vault response"))?;
    let marker = data
        .lines()
        .position(|line| line.starts_with("4.") && line.len() < 50);
    if !output.status.success() || marker.is_none() {
        return Err(store::error(
            "capture vault requires SQLCipher 4 with FTS5 and a working key",
        ));
    }
    Ok(data
        .lines()
        .skip(marker.unwrap() + 1)
        .collect::<Vec<_>>()
        .join("\n"))
}

fn purge_before() -> String {
    format!(
        "DELETE FROM captures WHERE utc_ms < {};",
        store::timestamp() - RETENTION_MS
    )
}

fn quote(value: &str) -> String {
    format!("CAST(X'{}' AS TEXT)", linux::hex(value.as_bytes()))
}

#[derive(Serialize)]
pub(super) struct Capture<'a> {
    pub id: &'a str,
    pub root: &'a str,
    pub kind: &'a str,
    pub cwd: &'a str,
    pub source: &'a str,
    pub text: &'a str,
    pub image: &'a [u8],
}

pub(super) fn record(locations: &Locations, item: Capture<'_>) -> io::Result<()> {
    let _lease = store::lock(&locations.state.join("vault.lock"))?;
    if !unlocked(locations) {
        return Err(store::error("capture vault is locked"));
    }
    let dir = store::root(locations, item.root)?.open()?;
    store::allowed(&dir, item.cwd, true)?;
    if item.text.len() > TEXT_LIMIT || item.image.len() > IMAGE_LIMIT {
        return Err(store::error("capture exceeds its payload limit"));
    }
    let key = secret(&id(locations, false)?, false)?;
    let id = quote(item.id);
    let body = format!(
        "BEGIN IMMEDIATE; {} INSERT INTO captures VALUES({id},{},{},{},{},{},X'{}');
         INSERT INTO capture_text VALUES({id},{}); COMMIT;",
        purge_before(),
        quote(item.root),
        quote(item.kind),
        quote(item.cwd),
        store::timestamp(),
        quote(item.source),
        linux::hex(item.image),
        quote(item.text)
    );
    sql(locations, &key, &body, 256)?;
    let db = store::open(locations)?;
    store::insert(
        &db,
        "capture",
        item.root,
        item.id,
        &serde_json::json!({"id":item.id,"kind":item.kind,"utc_ms":store::timestamp()}),
    )?;
    Ok(())
}

fn search(locations: &Locations, root: &str, query: &str) -> io::Result<()> {
    if query.is_empty() || query.len() > 400 || query.chars().any(char::is_control) {
        return Err(store::error("private search query is invalid"));
    }
    let dir = store::root(locations, root)?.open()?;
    let _lease = store::lock(&locations.state.join("vault.lock"))?;
    if !unlocked(locations) {
        return Err(store::error("capture vault is locked"));
    }
    let key = secret(&id(locations, false)?, false)?;
    let query = format!("\"{}\"", query.replace('"', "\"\""));
    let body = format!(
        "{} SELECT hex(json_object('id',c.id,'kind',c.kind,'cwd',c.cwd,'source',c.source,
             'utc_ms',c.utc_ms,'snippet',snippet(capture_text,1,'','','…',20)))
         FROM capture_text JOIN captures c ON c.id=capture_text.id
         WHERE c.root={} AND capture_text MATCH {} ORDER BY rank LIMIT 40;",
        purge_before(),
        quote(root),
        quote(&query)
    );
    let output = sql(locations, &key, &body, 256 * 1024)?;
    let mut hits = Vec::new();
    for line in output.lines() {
        let bytes = unhex(line)?;
        let hit: serde_json::Value = serde_json::from_slice(&bytes)?;
        if hit["cwd"]
            .as_str()
            .is_some_and(|cwd| store::allowed(&dir, cwd, true).is_ok())
            && (matches!(hit["kind"].as_str(), Some("terminal" | "screenshot"))
                || hit["source"]
                    .as_str()
                    .is_some_and(|path| store::allowed(&dir, path, false).is_ok()))
        {
            hits.push(hit);
        }
    }
    store::print(&hits)
}

fn hit(locations: &Locations, root: &str, id_value: &str) -> io::Result<()> {
    if !store::id(id_value) {
        return Err(store::error("invalid capture ID"));
    }
    let dir = store::root(locations, root)?.open()?;
    let _lease = store::lock(&locations.state.join("vault.lock"))?;
    if !unlocked(locations) {
        return Err(store::error("capture vault is locked"));
    }
    let key = secret(&id(locations, false)?, false)?;
    let body = format!(
        "{} SELECT hex(json_object('id',c.id,'kind',c.kind,'cwd',c.cwd,'source',c.source,
           'utc_ms',c.utc_ms,'body',t.body)) || '|' || hex(c.payload)
         FROM captures c JOIN capture_text t ON t.id=c.id WHERE c.root={} AND c.id={};",
        purge_before(),
        quote(root),
        quote(id_value)
    );
    let output = sql(locations, &key, &body, 2 * IMAGE_LIMIT + 12 * TEXT_LIMIT)?;
    let (metadata, image) = output
        .split_once('|')
        .ok_or_else(|| store::error("capture unavailable"))?;
    let mut hit: serde_json::Value = serde_json::from_slice(&unhex(metadata)?)?;
    if !hit["cwd"]
        .as_str()
        .is_some_and(|cwd| store::allowed(&dir, cwd, true).is_ok())
        || image.len() > 2 * IMAGE_LIMIT
    {
        return Err(store::error("capture is outside the current project scope"));
    }
    hit["image_bytes_hex"] = serde_json::Value::String(image.into());
    store::print(&hit)
}

fn unhex(line: &str) -> io::Result<Vec<u8>> {
    if !line.len().is_multiple_of(2) || !line.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(store::error("invalid vault response"));
    }
    (0..line.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&line[i..i + 2], 16)
                .map_err(|_| store::error("invalid vault response"))
        })
        .collect()
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    locations.prepare()?;
    let values: Vec<_> = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid vault argument"))
        })
        .collect::<io::Result<_>>()?;
    match values.as_slice() {
        ["status"] => store::print(&serde_json::json!({
            "unlocked":unlocked(locations), "screen_capture":"explicit import",
            "sqlcipher_installed":sqlcipher().is_file(),
            "secret_tool_installed":secret_tool().is_file(),
        })),
        ["unlock"] => {
            let _lease = store::lock(&locations.state.join("vault.lock"))?;
            let create = !locations.data.join("capture.sqlcipher").exists();
            let key = secret(&id(locations, create)?, create)?;
            sql(
                locations,
                &key,
                &format!("{SCHEMA} {}", purge_before()),
                1024,
            )?;
            fs::write(locked_path(locations), b"unlocked\n")?;
            store::print(&serde_json::json!({"unlocked":true}))
        }
        ["lock"] => {
            let _lease = store::lock(&locations.state.join("vault.lock"))?;
            match fs::remove_file(locked_path(locations)) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            store::print(&serde_json::json!({"unlocked":false}))
        }
        ["hit", root, id] => hit(locations, root, id),
        ["search", root, query] => search(locations, root, query),
        ["purge", root, "--yes"] => {
            store::root(locations, root)?.open()?;
            let _lease = store::lock(&locations.state.join("vault.lock"))?;
            if !unlocked(locations) {
                return Err(store::error("capture vault is locked"));
            }
            let key = secret(&id(locations, false)?, false)?;
            sql(
                locations,
                &key,
                &format!("DELETE FROM captures WHERE root={};", quote(root)),
                1024,
            )?;
            let db = store::open(locations)?;
            db.run(
                "DELETE FROM records WHERE kind='capture' AND root=?",
                &[crate::sqlite::Value::Text(root)],
            )?;
            store::print(&serde_json::json!({"purged":true}))
        }
        _ => Err(store::error(
            "usage: devatlas vault unlock|lock|status|search ROOT QUERY|purge ROOT --yes",
        )),
    }
}

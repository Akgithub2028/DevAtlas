use crate::{
    catalog::{self, Root},
    ipc::Locations,
    linux, policy,
    sqlite::{Db, Value::*},
};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs::File,
    io,
    path::{Component, Path},
};

pub(super) fn error(message: &str) -> io::Error {
    io::Error::other(message.to_owned())
}

pub(super) fn open(locations: &Locations) -> io::Result<Db> {
    locations.prepare()?;
    let db = Db::open(&locations.data.join("community.sqlite"), true)?;
    db.exec(
        "CREATE TABLE IF NOT EXISTS records(
            id TEXT PRIMARY KEY, kind TEXT NOT NULL, root TEXT NOT NULL,
            created INTEGER NOT NULL, body BLOB NOT NULL
        );
        CREATE INDEX IF NOT EXISTS records_scope ON records(kind,root,created,id);
        CREATE TABLE IF NOT EXISTS run_tokens(
            run TEXT PRIMARY KEY, digest TEXT NOT NULL, notebook INTEGER NOT NULL
        );",
    )?;
    Ok(db)
}

pub(super) fn catalog_db(locations: &Locations) -> io::Result<Db> {
    Ok(Db::open(&locations.data.join("catalog.sqlite"), false)?)
}

pub(super) fn root(locations: &Locations, id: &str) -> io::Result<Root> {
    let db = catalog_db(locations)?;
    catalog::roots(&db)?
        .into_iter()
        .find(|root| root.id == id && root.coverage != "revoked")
        .ok_or_else(|| error("root is not enrolled"))
}

pub(super) fn id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub(super) fn relative(path: &str, directory: bool) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && ((directory && path == ".")
            || (path.split('/').all(|part| !matches!(part, "." | ".." | ""))
                && Path::new(path)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))))
}

pub(super) fn allowed(root: &File, path: &str, directory: bool) -> io::Result<()> {
    if relative(path, directory)
        && ((directory && path == ".")
            || policy::path_allowed_as(root, Path::new(path), directory)?)
    {
        Ok(())
    } else {
        Err(error("path is outside the current root policy"))
    }
}

pub(super) fn file(root: &File, path: &str, directory: bool) -> io::Result<File> {
    allowed(root, path, directory)?;
    linux::open_beneath(
        root,
        Path::new(if path == "." { "" } else { path }),
        directory,
    )
}

pub(super) fn insert(
    db: &Db,
    kind: &str,
    root: &str,
    id: &str,
    value: &impl Serialize,
) -> io::Result<()> {
    let data = serde_json::to_vec(value)?;
    db.transaction(|| insert_row(db, kind, root, id, &data))?;
    Ok(())
}

pub(super) fn insert_row(
    db: &Db,
    kind: &str,
    root: &str,
    id: &str,
    data: &[u8],
) -> crate::sqlite::Result<()> {
    if data.len() > 1024 * 1024
        || db.scalar("SELECT count(*) FROM records", &[])? >= 50_000
        || db.scalar("SELECT coalesce(sum(length(body)),0) FROM records", &[])? + data.len() as i64
            > 64 * 1024 * 1024
    {
        return Err(crate::sqlite::Error(13));
    }
    db.run(
        "INSERT INTO records(id,kind,root,created,body) VALUES(?,?,?,?,?)",
        &[
            Text(id),
            Text(kind),
            Text(root),
            Int(timestamp()),
            Blob(data),
        ],
    )
}

pub(super) fn replace(db: &Db, kind: &str, id: &str, value: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec(value)?;
    if data.len() > 1024 * 1024 {
        return Err(error("record exceeds its size limit"));
    }
    db.run(
        "UPDATE records SET body=? WHERE kind=? AND id=?",
        &[Blob(&data), Text(kind), Text(id)],
    )?;
    Ok(())
}

pub(super) fn get<T: DeserializeOwned>(db: &Db, kind: &str, id: &str) -> io::Result<T> {
    let mut row = db.prepare("SELECT body FROM records WHERE kind=? AND id=?")?;
    row.bind(&[Text(kind), Text(id)])?;
    if !row.next()? {
        return Err(error("record not found"));
    }
    Ok(serde_json::from_slice(row.blob(0))?)
}

pub(super) fn list<T: DeserializeOwned>(
    db: &Db,
    kind: &str,
    root: &str,
    limit: i64,
) -> io::Result<Vec<T>> {
    let mut row = db.prepare(
        "SELECT body FROM records WHERE kind=? AND root=? ORDER BY created DESC,id DESC LIMIT ?",
    )?;
    row.bind(&[Text(kind), Text(root), Int(limit)])?;
    let mut records = Vec::new();
    while row.next()? {
        records.push(serde_json::from_slice(row.blob(0))?);
    }
    Ok(records)
}

pub(super) fn timestamp() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub(super) fn lock(path: &Path) -> io::Result<File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

pub(super) fn print(value: &impl Serialize) -> io::Result<()> {
    use std::io::Write;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)
}

use super::{store, sync, sync_crypto::EncryptedObject};
use crate::{
    ipc::Locations,
    sqlite::{Db, Value::*},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{io, path::Path};

const MAX_BODY: usize = super::control_protocol::MAX_ENVELOPE;
const MAX_PENDING_BYTES: i64 = 256 * 1024 * 1024;
const MAX_RECORDS: i64 = 10_000;

#[derive(Serialize)]
struct Revision {
    collection: String,
    object: String,
    revision: String,
    parent: String,
    epoch: u64,
    bytes: u64,
    sha256: String,
    sent: bool,
}

fn open(locations: &Locations) -> io::Result<Db> {
    let db = Db::open(&locations.data.join("sync-outbox.sqlite"), true)?;
    db.exec("PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS revisions (
            collection TEXT NOT NULL, object TEXT NOT NULL, revision TEXT NOT NULL,
            parent TEXT NOT NULL, epoch INTEGER NOT NULL, bytes INTEGER NOT NULL,
            sha256 TEXT NOT NULL, ciphertext BLOB, created INTEGER NOT NULL,
            PRIMARY KEY(collection, object, revision));
        CREATE INDEX IF NOT EXISTS revisions_pending ON revisions(collection, created) WHERE ciphertext IS NOT NULL;")?;
    Ok(db)
}

pub(super) fn checksum(bytes: &[u8]) -> String {
    crate::linux::hex(&Sha256::digest(bytes))
}

pub(super) fn pending(
    locations: &Locations,
    collection: &str,
    version: &super::control_protocol::Version,
) -> io::Result<Option<Vec<u8>>> {
    ids(collection, &version.object, &version.revision)?;
    let db = open(locations)?;
    let mut row = db.prepare(
        "SELECT sha256,ciphertext FROM revisions WHERE collection=? AND object=? AND revision=?",
    )?;
    row.bind(&[
        Text(collection),
        Text(&version.object),
        Text(&version.revision),
    ])?;
    if !row.next()? {
        return Err(store::error("revision is outside the local outbox"));
    }
    let bytes = row.blob(1);
    if bytes.is_empty() {
        return Ok(None);
    }
    if checksum(bytes) != row.text(0) {
        return Err(store::error(
            "queued ciphertext failed checksum verification",
        ));
    }
    Ok(Some(bytes.to_vec()))
}

pub(super) fn confirm(
    locations: &Locations,
    collection: &str,
    entry: &super::control_protocol::Entry,
) -> io::Result<()> {
    let version = &entry.intent.version;
    ids(collection, &version.object, &version.revision)?;
    let db = open(locations)?;
    let matches = db.scalar("SELECT count(*) FROM revisions WHERE collection=? AND object=? AND revision=? AND sha256=?",
        &[Text(collection), Text(&version.object), Text(&version.revision), Text(&entry.intent.sha256)])?;
    if matches != 1 || entry.cursor <= 0 {
        return Err(store::error("receipt does not match the queued revision"));
    }
    db.transaction(|| db.run("UPDATE revisions SET ciphertext=NULL WHERE collection=? AND object=? AND revision=? AND sha256=?",
        &[Text(collection), Text(&version.object), Text(&version.revision), Text(&entry.intent.sha256)]))?;
    Ok(())
}

fn ids(collection: &str, object: &str, revision: &str) -> io::Result<()> {
    if [collection, object, revision].into_iter().all(store::id) {
        Ok(())
    } else {
        Err(store::error("invalid encrypted outbox identity"))
    }
}

pub(super) fn enqueue(
    locations: &Locations,
    collection: &str,
    encrypted: EncryptedObject,
) -> io::Result<()> {
    let header = &encrypted.header;
    ids(collection, &header.object, &header.revision)?;
    sync::validate_pending(locations, collection, &encrypted)?;
    let body = serde_json::to_vec(&encrypted)?;
    if body.len() > MAX_BODY {
        return Err(store::error("encrypted object exceeds the outbox limit"));
    }
    let sha256 = checksum(&body);
    let db = open(locations)?;
    let inserted = db.transaction(|| {
        let mut previous = db.prepare(
            "SELECT sha256 FROM revisions WHERE collection=? AND object=? AND revision=?",
        )?;
        previous.bind(&[
            Text(collection),
            Text(&header.object),
            Text(&header.revision),
        ])?;
        if previous.next()? {
            return Ok(previous.text(0) == sha256);
        }
        drop(previous);
        let bytes = db.scalar(
            "SELECT coalesce(sum(length(ciphertext)),0) FROM revisions",
            &[],
        )?;
        let records = db.scalar("SELECT count(*) FROM revisions", &[])?;
        if bytes + body.len() as i64 > MAX_PENDING_BYTES || records >= MAX_RECORDS {
            return Err(crate::sqlite::Error(13));
        }
        db.run(
            "INSERT INTO revisions VALUES(?,?,?,?,?,?,?,?,?)",
            &[
                Text(collection),
                Text(&header.object),
                Text(&header.revision),
                Text(header.parent.as_deref().unwrap_or_default()),
                Int(header.epoch as i64),
                Int(body.len() as i64),
                Text(&sha256),
                Blob(&body),
                Int(store::timestamp()),
            ],
        )?;
        Ok(true)
    })?;
    if !inserted {
        return Err(store::error(
            "revision already queued with a different signed envelope",
        ));
    }
    store::print(
        &serde_json::json!({"queued": true, "object": header.object, "revision": header.revision, "sha256": sha256}),
    )
}

pub(super) fn list(locations: &Locations, collection: &str) -> io::Result<()> {
    if !store::id(collection) {
        return Err(store::error("invalid encrypted collection"));
    }
    let db = open(locations)?;
    let mut row = db.prepare(
        "SELECT object,revision,parent,epoch,bytes,sha256,ciphertext IS NULL FROM revisions
        WHERE collection=? ORDER BY created,object,revision LIMIT 10000",
    )?;
    row.bind(&[Text(collection)])?;
    let mut found = Vec::new();
    while row.next()? {
        found.push(Revision {
            collection: collection.into(),
            object: row.text(0),
            revision: row.text(1),
            parent: row.text(2),
            epoch: row.int(3) as u64,
            bytes: row.int(4) as u64,
            sha256: row.text(5),
            sent: row.int(6) == 1,
        });
    }
    store::print(&found)
}

pub(super) fn deliver(
    locations: &Locations,
    collection: &str,
    object: &str,
    revision: &str,
    directory: &Path,
) -> io::Result<()> {
    ids(collection, object, revision)?;
    if !directory.is_dir() {
        return Err(store::error(
            "select an existing encrypted transfer directory",
        ));
    }
    let db = open(locations)?;
    let mut row = db.prepare(
        "SELECT sha256,ciphertext FROM revisions WHERE collection=? AND object=? AND revision=?",
    )?;
    row.bind(&[Text(collection), Text(object), Text(revision)])?;
    if !row.next()? {
        return Err(store::error("revision is outside the local outbox"));
    }
    let expected = row.text(0);
    let body = row.blob(1).to_vec();
    drop(row);
    let path = directory.join(format!("{collection}.{object}.{revision}.devatlas"));
    if !path.exists() {
        if body.is_empty() {
            return Err(store::error("verified revision was already delivered"));
        }
        if checksum(&body) != expected {
            return Err(store::error(
                "queued ciphertext failed checksum verification",
            ));
        }
        let envelope: EncryptedObject = serde_json::from_slice(&body)?;
        sync::validate_pending(locations, collection, &envelope)?;
        match sync::publish(&path, &body, false) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let written = sync::bounded(sync::private_file(&path)?, MAX_BODY)?;
    if checksum(&written) != expected {
        return Err(store::error(
            "transfer destination has different immutable content",
        ));
    }
    db.transaction(|| db.run("UPDATE revisions SET ciphertext=NULL WHERE collection=? AND object=? AND revision=? AND sha256=?",
        &[Text(collection), Text(object), Text(revision), Text(&expected)]))?;
    store::print(&serde_json::json!({"sent": true, "path": path, "sha256": expected}))
}

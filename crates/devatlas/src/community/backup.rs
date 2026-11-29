use super::{
    runs, store, sync,
    sync_crypto::EncryptedObject,
    workspace::{self, Snapshot},
};
use crate::{ipc::Locations, linux, sqlite::Db};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{self, Read},
};

const MAX_ITEMS: usize = 32;
const MAX_OBJECT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SELECTION_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const MAX_SNAPSHOT_BYTES: usize = 256 * 1024;

#[derive(Serialize)]
struct Object {
    kind: &'static str,
    name: String,
    snapshot: Option<String>,
    bytes: u64,
    digest: String,
}

#[derive(Serialize)]
struct Selection {
    version: u32,
    logical_root: String,
    metadata: Vec<Object>,
    explicit_files: Vec<Object>,
    bytes: u64,
}

fn snapshot_payload(
    locations: &Locations,
    db: &Db,
    root: &str,
    logical_root: &str,
    id: &str,
) -> io::Result<(String, Vec<u8>)> {
    let mut snapshot = Snapshot::load(locations, db, id)?;
    if snapshot.root != root {
        return Err(store::error(
            "snapshot does not belong to the selected root",
        ));
    }
    // A collection-level root mapping replaces the installation-specific ID.
    snapshot.root = logical_root.into();
    let payload = serde_json::to_vec(&snapshot)?;
    if payload.len() > MAX_SNAPSHOT_BYTES {
        return Err(store::error(
            "snapshot exceeds the backup metadata size limit",
        ));
    }
    Ok((snapshot.label, payload))
}

fn selection_digest(selected: &Selection) -> io::Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(selected)?)
        .to_hex()
        .to_string())
}

fn selection(
    locations: &Locations,
    root: &str,
    logical_root: &str,
    filters: &[&str],
) -> io::Result<Selection> {
    if !store::id(logical_root) {
        return Err(store::error("a 32-character logical root ID is required"));
    }
    let (filters, incomplete) = filters.as_chunks::<2>();
    if !incomplete.is_empty() || filters.len() > MAX_ITEMS {
        return Err(store::error(
            "select up to 32 individual snapshots or files",
        ));
    }
    let mut snapshots = BTreeSet::new();
    let mut files = BTreeSet::new();
    for pair in filters {
        match pair {
            ["--snapshot", id] if store::id(id) => {
                snapshots.insert(*id);
            }
            ["--file", path] if store::relative(path, false) => {
                files.insert(*path);
            }
            _ => {
                return Err(store::error(
                    "select each snapshot with --snapshot ID or file with --file RELATIVE_PATH",
                ))
            }
        }
    }
    let enrolled = store::root(locations, root)?;
    let dir = enrolled.open()?;
    let mut plan = Selection {
        version: 1,
        logical_root: logical_root.into(),
        metadata: Vec::new(),
        explicit_files: Vec::new(),
        bytes: 0,
    };
    if !snapshots.is_empty() {
        let db = Db::open(&locations.data.join("community.sqlite"), false)?;
        for id in snapshots {
            let (label, payload) = snapshot_payload(locations, &db, root, logical_root, id)?;
            let bytes = payload.len() as u64;
            plan.bytes += bytes;
            plan.metadata.push(Object {
                kind: "snapshot_metadata",
                name: label,
                snapshot: Some(id.into()),
                bytes,
                digest: blake3::hash(&payload).to_hex().to_string(),
            });
        }
    }
    for path in files {
        let file = store::file(&dir, path, false)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.len() > MAX_OBJECT_BYTES
            || plan.bytes + meta.len() > MAX_SELECTION_BYTES
        {
            return Err(store::error(
                "explicit backup file exceeds object or selection limits",
            ));
        }
        let version = runs::version_bounded(
            &dir,
            path,
            MAX_OBJECT_BYTES.min(MAX_SELECTION_BYTES - plan.bytes),
        )?;
        plan.bytes += version.bytes;
        plan.explicit_files.push(Object {
            kind: "explicit_file",
            name: path.into(),
            snapshot: None,
            bytes: version.bytes,
            digest: version.digest,
        });
    }
    Ok(plan)
}

fn seal(
    locations: &Locations,
    root: &str,
    logical_root: &str,
    collection: &str,
    id: &str,
    approval: &str,
) -> io::Result<()> {
    let selection = selection(locations, root, logical_root, &["--snapshot", id])?;
    if selection_digest(&selection)? != approval {
        return Err(store::error(
            "backup preview approval is stale or does not match this snapshot",
        ));
    }
    let db = Db::open(&locations.data.join("community.sqlite"), false)?;
    let (_, payload) = snapshot_payload(locations, &db, root, logical_root, id)?;
    let payload_digest = blake3::hash(&payload).to_hex();
    if selection.metadata[0].digest != payload_digest.as_str() {
        return Err(store::error("snapshot changed after backup preview"));
    }
    store::print(&sync::seal_bytes(
        locations,
        collection,
        id,
        &payload_digest[..32],
        None,
        &payload,
    )?)
}

fn recover(
    locations: &Locations,
    root: &str,
    logical_root: &str,
    collection: &str,
    max_bytes: usize,
) -> io::Result<()> {
    store::print(&recover_from(
        locations,
        root,
        logical_root,
        collection,
        max_bytes,
        io::stdin().lock(),
    )?)
}

pub(super) fn recover_from(
    locations: &Locations,
    root: &str,
    logical_root: &str,
    collection: &str,
    max_bytes: usize,
    input: impl Read,
) -> io::Result<serde_json::Value> {
    if !store::id(logical_root) || max_bytes == 0 || max_bytes > MAX_SNAPSHOT_BYTES {
        return Err(store::error("invalid recovery root mapping or quota"));
    }
    locations.prepare()?;
    let enrolled = store::root(locations, root)?;
    enrolled.open()?;
    const RESERVE: u64 = 2_000_000_000;
    if linux::space(&locations.data).min(linux::space(&enrolled.path))
        < RESERVE + (max_bytes * 4) as u64
    {
        return Err(store::error(
            "insufficient free space for verified snapshot recovery",
        ));
    }
    let mut packet = Vec::new();
    let limit = (max_bytes + 16).div_ceil(3) * 4 + 8192;
    input.take(limit as u64 + 1).read_to_end(&mut packet)?;
    if packet.len() > limit {
        return Err(store::error(
            "encrypted snapshot exceeds the recovery quota",
        ));
    }
    let object: EncryptedObject = serde_json::from_slice(&packet)?;
    let payload = sync::open_bytes(locations, collection, &object)?;
    if payload.len() > max_bytes {
        return Err(store::error("verified snapshot exceeds the recovery quota"));
    }
    let snapshot: Snapshot = serde_json::from_slice(&payload)?;
    let revision = blake3::hash(&payload).to_hex();
    if snapshot.root != logical_root
        || snapshot.id != object.header.object
        || revision[..32] != object.header.revision
    {
        return Err(store::error(
            "snapshot does not match the approved mapping or authenticated version",
        ));
    }
    let binding = serde_json::to_vec(&(
        "DevAtlas recovered snapshot v1",
        collection,
        root,
        snapshot.id.as_str(),
        &object.header.revision,
    ))?;
    let id = blake3::hash(&binding).to_hex();
    let stored = workspace::recover(locations, root, &id[..32], snapshot)?;
    Ok(
        serde_json::json!({"snapshot": stored, "collection": collection, "revision": object.header.revision}),
    )
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let args = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid backup preview argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    match args.as_slice() {
        ["preview", root, logical_root, items @ ..] => {
            let selected = selection(locations, root, logical_root, items)?;
            let digest = selection_digest(&selected)?;
            store::print(&serde_json::json!({"selection": selected, "selection_digest": digest}))
        }
        ["seal", root, logical_root, collection, id, "--approve", approval] => seal(locations, root, logical_root, collection, id, approval),
        ["recover", root, logical_root, collection] => recover(locations, root, logical_root, collection, MAX_SNAPSHOT_BYTES),
        ["recover", root, logical_root, collection, "--max-bytes", limit] => recover(locations, root, logical_root, collection,
            limit.parse().map_err(|_| store::error("invalid recovery quota"))?),
        _ => Err(store::error("usage: devatlas backup preview ROOT LOGICAL_ROOT [--snapshot ID] [--file RELATIVE_PATH] | seal ROOT LOGICAL_ROOT COLLECTION SNAPSHOT --approve DIGEST | recover ROOT LOGICAL_ROOT COLLECTION [--max-bytes N]")),
    }
}

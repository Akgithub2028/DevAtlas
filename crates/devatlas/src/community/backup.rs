use super::{runs, store, workspace::Snapshot};
use crate::{ipc::Locations, sqlite::Db};
use serde::Serialize;
use std::{collections::BTreeSet, ffi::OsString, io};

const MAX_ITEMS: usize = 32;
const MAX_OBJECT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SELECTION_BYTES: u64 = 256 * 1024 * 1024;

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
            let mut snapshot = Snapshot::load(locations, &db, id)?;
            if snapshot.root != root {
                return Err(store::error(
                    "snapshot does not belong to the selected root",
                ));
            }
            // The payload uses a collection-level mapping. Machine-specific absolute
            // root paths and the workspace index never enter a backup selection.
            snapshot.root = logical_root.into();
            let payload = serde_json::to_vec(&snapshot)?;
            let bytes = payload.len() as u64;
            if bytes > 256 * 1024 {
                return Err(store::error(
                    "snapshot exceeds the backup metadata size limit",
                ));
            }
            plan.bytes += bytes;
            plan.metadata.push(Object {
                kind: "snapshot_metadata",
                name: snapshot.label,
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

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let args = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid backup preview argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let ["preview", root, logical_root, items @ ..] = args.as_slice() else {
        return Err(store::error("usage: devatlas backup preview ROOT LOGICAL_ROOT [--snapshot ID] [--file RELATIVE_PATH] ..."));
    };
    let selected = selection(locations, root, logical_root, items)?;
    let digest = blake3::hash(&serde_json::to_vec(&selected)?)
        .to_hex()
        .to_string();
    store::print(&serde_json::json!({"selection": selected, "selection_digest": digest}))
}

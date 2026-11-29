use super::{
    runs::{self, Version},
    store,
};
use crate::{
    catalog,
    ipc::Locations,
    linux,
    sqlite::{Db, Value::*},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::File,
    io,
    os::unix::fs::MetadataExt,
};

const MAX_FILES: i64 = 220;
const MAX_HASHED: u64 = 256 * 1024 * 1024;
const KIND: &str = "storage_plan";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct FileVersion {
    path: String,
    revision: Version,
    allocated: u64,
    links: u64,
}

fn inspect(dir: &File, path: &str) -> io::Result<FileVersion> {
    let fd = store::file(dir, path, false)?;
    let meta = fd.metadata()?;
    let revision = runs::version(dir, path)?;
    if linux::Stamp::from(fd.metadata()?) != linux::Stamp::from(meta.clone())
        || meta.dev() as i64 != revision.dev
        || meta.ino() as i64 != revision.ino
        || meta.len() != revision.bytes
    {
        return Err(store::error("file changed during storage review"));
    }
    Ok(FileVersion {
        path: path.into(),
        revision,
        allocated: meta.blocks().saturating_mul(512),
        links: meta.nlink(),
    })
}

fn review(locations: &Locations, root: &str) -> io::Result<()> {
    let dir = store::root(locations, root)?.open()?;
    let db = store::catalog_db(locations)?;
    let mut row = db.prepare(
        "SELECT path,kind,size FROM files WHERE root=?1 AND size>0 AND (kind,size) IN (
             SELECT kind,size FROM files WHERE root=?1 AND size>0 GROUP BY kind,size HAVING count(*)>1
         ) ORDER BY size DESC,path LIMIT ?2",
    )?;
    row.bind(&[Text(root), Int(MAX_FILES + 1)])?;
    let mut groups = BTreeMap::<(String, u64, String), Vec<FileVersion>>::new();
    let mut hashed = 0;
    let mut examined = 0;
    let mut partial = false;
    while row.next()? {
        examined += 1;
        let size = row.int(2) as u64;
        if examined > MAX_FILES || hashed + size > MAX_HASHED {
            partial = true;
            continue;
        }
        let Ok(path) = std::str::from_utf8(row.blob(0)) else {
            continue;
        };
        // Check the current size before proceeding with the bounded hashing budget.
        let Ok(metadata) = store::file(&dir, path, false).and_then(|file| file.metadata()) else {
            continue;
        };
        if metadata.len() != size {
            partial = true;
            continue;
        }
        hashed += size;
        let Ok(file) = inspect(&dir, path) else {
            partial = true;
            continue;
        };
        groups
            .entry((
                row.text(1),
                file.revision.bytes,
                file.revision.digest.clone(),
            ))
            .or_default()
            .push(file);
    }
    let protected = protected_paths(locations, root)?;
    let groups: Vec<_> = groups.into_iter().filter_map(|((kind, bytes, digest), files)| {
        (files.len() >= 2).then(|| {
            let mut inodes = BTreeSet::new();
            let copies: Vec<_> = files.iter().map(|item| {
                inodes.insert((item.revision.dev, item.revision.ino));
                serde_json::json!({"path":item.path,"allocated_bytes":item.allocated,
                    "hardlinks":item.links,"protected":protected.contains(&item.path)})
            }).collect();
            serde_json::json!({"kind":kind,"blake3":digest,"bytes":bytes,"copies":copies,"distinct_inodes":inodes.len()})
        })
    }).collect();
    store::print(
        &serde_json::json!({"root":root,"exact_groups":groups,"hashed_bytes":hashed,"partial":partial}),
    )
}

fn protected_paths(locations: &Locations, root: &str) -> io::Result<BTreeSet<String>> {
    let db = store::open(locations)?;
    let mut row = db.prepare(
        "SELECT json_extract(value,'$.path') FROM records, json_each(CAST(body AS TEXT),'$.environment')
         WHERE records.root=?1 AND kind='snapshot'
         UNION SELECT json_extract(CAST(body AS TEXT),'$.path') FROM records WHERE records.root=?1 AND kind='artifact'
         UNION SELECT json_extract(value,'$.path') FROM records,json_each(CAST(body AS TEXT),'$.inputs')
         WHERE records.root=?1 AND kind='run'",
    )?;
    row.bind(&[Text(root)])?;
    let mut paths = BTreeSet::new();
    while row.next()? {
        paths.insert(row.text(0));
    }
    Ok(paths)
}

#[derive(Deserialize, Serialize)]
struct Plan {
    id: String,
    root: String,
    expires_utc_ms: i64,
    keeper: FileVersion,
    moves: Vec<FileVersion>,
    estimated_upper_bound: u64,
}

#[derive(Deserialize, Serialize)]
struct Review {
    schema: u32,
    hash: String,
    plan: Plan,
    journal: Vec<MoveState>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MoveState {
    Pending,
    Started,
    Trashed,
    Conflict,
    Restored,
}

fn hash(plan: &Plan) -> io::Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(plan)?)
        .to_hex()
        .to_string())
}

fn preview(
    locations: &Locations,
    db: &Db,
    root: &str,
    keeper: &str,
    paths: &[&str],
) -> io::Result<()> {
    if paths.is_empty()
        || paths.len() > 16
        || paths.iter().any(|path| *path == keeper)
        || paths.iter().collect::<BTreeSet<_>>().len() != paths.len()
    {
        return Err(store::error(
            "choose one distinct keeper and between one and sixteen unique moves",
        ));
    }
    let dir = store::root(locations, root)?.open()?;
    let keeper = inspect(&dir, keeper)?;
    if keeper.revision.bytes > MAX_HASHED / (paths.len() as u64 + 1) {
        return Err(store::error("storage plan exceeds the hashing budget"));
    }
    let protected = protected_paths(locations, root)?;
    let mut moves = Vec::new();
    let mut estimate = 0u64;
    for path in paths {
        if protected.contains(*path) {
            return Err(store::error(
                "selected file is a protected snapshot or lineage anchor",
            ));
        }
        let file = inspect(&dir, path)?;
        if file.revision.digest != keeper.revision.digest
            || file.revision.bytes != keeper.revision.bytes
        {
            return Err(store::error(
                "each selected file must exactly match the retained file",
            ));
        }
        if file.links == 1
            && (file.revision.dev, file.revision.ino) != (keeper.revision.dev, keeper.revision.ino)
        {
            estimate = estimate.saturating_add(file.allocated);
        }
        moves.push(file);
    }
    let plan = Plan {
        id: catalog::random_id()?,
        root: root.into(),
        expires_utc_ms: store::timestamp() + 900_000,
        estimated_upper_bound: estimate,
        keeper,
        moves,
    };
    let review = Review {
        schema: 1,
        hash: hash(&plan)?,
        journal: vec![MoveState::Pending; plan.moves.len()],
        plan,
    };
    store::insert(db, KIND, root, &review.plan.id, &review)?;
    print_review(&review)
}

fn print_review(review: &Review) -> io::Result<()> {
    store::print(
        &serde_json::json!({"review":review,"data_bytes_reclaimed":0,
        "estimate_basis":"allocated blocks before trash is emptied, excluding shared inode links; other sharing may reduce reclaim"}),
    )
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let values = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid storage argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let db = store::open(locations)?;
    match values.as_slice() {
        ["review", root] => review(locations, root),
        ["plan", root, keep, paths @ ..] => preview(locations, &db, root, keep, paths),
        ["inspect", id] => {
            let review: Review = store::get(&db, KIND, id)?;
            store::root(locations, &review.plan.root)?.open()?;
            print_review(&review)
        }
        _ => Err(store::error(
            "usage: devatlas storage review ROOT | plan ROOT KEEP MOVE... | inspect PLAN",
        )),
    }
}

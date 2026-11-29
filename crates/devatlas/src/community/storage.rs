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
    ffi::{CString, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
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
    let duplicate_datasets = groups
        .iter()
        .flat_map(|group| group["copies"].as_array().into_iter().flatten())
        .filter_map(|copy| copy["path"].as_str())
        .filter(|path| {
            path.ends_with(".parquet") || path.ends_with(".csv") || path.ends_with(".jsonl")
        })
        .collect::<BTreeSet<_>>();
    let (candidates, variants) =
        candidates(locations, &db, &dir, root, &protected, &duplicate_datasets)?;
    store::print(&serde_json::json!({"root":root,"exact_groups":groups,
        "candidates":candidates,"screenshot_variants":variants,
        "hashed_bytes":hashed,"partial":partial}))
}

fn candidates(
    locations: &Locations,
    db: &Db,
    directory: &File,
    root: &str,
    protected: &BTreeSet<String>,
    duplicate_datasets: &BTreeSet<&str>,
) -> io::Result<(Vec<serde_json::Value>, Vec<serde_json::Value>)> {
    let mut result = Vec::new();
    let mut images = Vec::<(String, u64)>::new();
    let old = catalog::now() - 90 * 24 * 3600;
    let mut row = db.prepare(
        "SELECT path,kind,mtime,size FROM files WHERE root=?1 AND (
             kind='image' OR ext IN ('ckpt','safetensors','pt','onnx','parquet','csv','jsonl','o','a','so')
             OR mtime<?2) ORDER BY mtime DESC,id DESC LIMIT 100",
    )?;
    row.bind(&[Text(root), Int(old * 1_000_000_000)])?;
    let db = store::open(locations)?;
    let mut used = db.prepare(
        "SELECT max(created) FROM records AS r WHERE r.root=?1 AND (
           r.kind='artifact' AND json_extract(CAST(r.body AS TEXT),'$.direction')='input'
             AND json_extract(CAST(r.body AS TEXT),'$.path')=?2
           OR r.kind='run' AND EXISTS(SELECT 1 FROM json_each(CAST(r.body AS TEXT),'$.inputs')
             WHERE json_extract(value,'$.path')=?2))",
    )?;
    while row.next()? {
        let Ok(path) = std::str::from_utf8(row.blob(0)) else {
            continue;
        };
        let Ok(file) = store::file(directory, path, false) else {
            continue;
        };
        let kind = row.text(1);
        let ext = path.rsplit('.').next().unwrap_or_default();
        let modified = row.int(2) / 1_000_000_000;
        if kind == "image" && images.len() < 16 && row.int(3) <= 8 * 1024 * 1024 {
            if let Ok(hash) = perceptual_hash(&file) {
                images.push((path.into(), hash));
            }
        }
        used.bind(&[Text(root), Text(path)])?;
        let last_use = if used.next()? { used.int(0) } else { 0 };
        let reason = if duplicate_datasets.contains(path) {
            "exact_dataset_copy"
        } else if ["ckpt", "safetensors", "pt", "onnx"].contains(&ext) && last_use == 0 {
            "checkpoint_without_recorded_use"
        } else if ["o", "a", "so"].contains(&ext)
            || path.split('/').any(|part| matches!(part, "build" | "out"))
        {
            "possible_build_output"
        } else if modified < old && last_use < old * 1000 {
            "stale_file_with_limited_use_evidence"
        } else {
            continue;
        };
        result.push(serde_json::json!({"path":path,"reason":reason,"last_modified_utc_ms":modified*1000,
            "last_recorded_use_utc_ms":(last_use>0).then_some(last_use),"protected":protected.contains(path),
            "confidence":if reason == "exact_dataset_copy" { "digest_match" } else { "candidate" }}));
    }
    let mut variants = Vec::new();
    for (idx, (first, a)) in images.iter().enumerate() {
        for (second, b) in images.iter().skip(idx + 1) {
            let distance = (a ^ b).count_ones();
            if distance <= 6 {
                variants.push(serde_json::json!({"paths":[first,second],"distance":distance,
                    "algorithm":"dHash-64","evidence":"perceptual candidate; compare both originals"}));
            }
        }
    }
    variants.sort_by_key(|entry| entry["distance"].as_u64().unwrap_or_default());
    variants.truncate(24);
    Ok((result, variants))
}

fn perceptual_hash(file: &File) -> io::Result<u64> {
    let bytes = crate::worker::run(
        "/usr/bin/ffmpeg",
        &[
            "-nostdin",
            "-v",
            "error",
            "-max_alloc",
            "41943040",
            "-threads",
            "1",
            "-max_pixels",
            "20000000",
            "-protocol_whitelist",
            "fd",
            "-i",
            "fd:",
            "-map",
            "0:v:0",
            "-vf",
            "scale=9:8,format=gray",
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ],
        linux::readable(file)?,
        72,
        std::time::Duration::from_millis(800),
        || false,
    )
    .map_err(|_| store::error("restricted image fingerprint unavailable"))?;
    if bytes.len() != 72 {
        return Err(store::error("invalid fingerprint dimensions"));
    }
    let mut hash = 0;
    for row in bytes.chunks_exact(9) {
        for pair in row.windows(2) {
            hash = (hash << 1) | u64::from(pair[0] > pair[1]);
        }
    }
    Ok(hash)
}

fn protected_paths(locations: &Locations, root: &str) -> io::Result<BTreeSet<String>> {
    let db = store::open(locations)?;
    let mut row = db.prepare(
        "SELECT json_extract(value,'$.path') FROM records, json_each(CAST(body AS TEXT),'$.environment')
         WHERE records.root=?1 AND kind='snapshot'
         UNION SELECT json_extract(CAST(body AS TEXT),'$.path') FROM records WHERE records.root=?1 AND kind='artifact'
         UNION SELECT json_extract(value,'$.path') FROM records,json_each(CAST(body AS TEXT),'$.inputs')
         WHERE records.root=?1 AND kind='run'
         UNION SELECT json_extract(value,'$.path') FROM records,json_each(CAST(body AS TEXT),'$.editor.tabs')
         WHERE records.root=?1 AND kind='snapshot'
         UNION SELECT json_extract(CAST(body AS TEXT),'$.compose.file') FROM records
         WHERE records.root=?1 AND kind='snapshot' AND json_extract(CAST(body AS TEXT),'$.compose.file') IS NOT NULL",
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

fn open_trash(path: &Path) -> io::Result<File> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let directory = linux::open_root(path)?;
    let meta = directory.metadata()?;
    if meta.uid() != linux::uid() || meta.mode() & 0o077 != 0 {
        return Err(store::error(
            "trash directory is not private and user-owned",
        ));
    }
    Ok(directory)
}

struct Trash {
    files: File,
    info: File,
}

fn trash(locations: &Locations) -> io::Result<Trash> {
    let path = locations
        .data
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .join("Trash");
    open_trash(&path)?;
    Ok(Trash {
        files: open_trash(&path.join("files"))?,
        info: open_trash(&path.join("info"))?,
    })
}

fn parent(dir: &File, path: &str) -> io::Result<(File, String)> {
    store::allowed(dir, path, false)?;
    let (parent, name) = path.rsplit_once('/').unwrap_or((".", path));
    Ok((store::file(dir, parent, true)?, name.into()))
}

fn rename(source: &File, name: &str, target: &File, next: &str) -> io::Result<()> {
    let name = CString::new(name)?;
    let next = CString::new(next)?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            source.as_raw_fd(),
            name.as_ptr(),
            target.as_raw_fd(),
            next.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn same_bytes(dir: &File, first: &str, second: &str) -> io::Result<bool> {
    let mut first = linux::readable(&store::file(dir, first, false)?)?;
    let mut second = linux::readable(&store::file(dir, second, false)?)?;
    let mut a = [0u8; 8192];
    let mut b = [0u8; 8192];
    let mut bytes = 0;
    loop {
        let one = first.read(&mut a)?;
        bytes += one;
        if bytes as u64 > MAX_HASHED {
            return Ok(false);
        }
        if one == 0 {
            return Ok(second.read(&mut b[..1])? == 0);
        }
        if second.read_exact(&mut b[..one]).is_err() || a[..one] != b[..one] {
            return Ok(false);
        }
    }
}

fn entry(plan: &Plan, index: usize) -> String {
    format!("devatlas-{}-{index}", plan.id)
}

fn metadata_path(trash: &Trash, name: &str) -> PathBuf {
    linux::fd_path(&trash.info).join(format!("{name}.trashinfo"))
}

fn write_info(trash: &Trash, name: &str, original: &Path) -> io::Result<()> {
    let path: String = original
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|&byte| {
            if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    let mut time: libc::tm = unsafe { std::mem::zeroed() };
    let now = catalog::now() as libc::time_t;
    let mut formatted = [0; 32];
    unsafe {
        libc::localtime_r(&now, &mut time);
        libc::strftime(
            formatted.as_mut_ptr(),
            formatted.len(),
            c"%Y-%m-%dT%H:%M:%S".as_ptr(),
            &time,
        );
    }
    let date = unsafe { std::ffi::CStr::from_ptr(formatted.as_ptr()) }.to_string_lossy();
    let info_path = metadata_path(trash, name);
    let mut info = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&info_path)?;
    let result = writeln!(info, "[Trash Info]\nPath={path}\nDeletionDate={date}")
        .and_then(|()| info.sync_all());
    if result.is_err() {
        let _ = fs::remove_file(info_path);
    }
    result
}

fn trash_one(
    dir: &File,
    root_path: &Path,
    trash: &Trash,
    keeper: &FileVersion,
    item: &FileVersion,
    name: &str,
) -> io::Result<()> {
    if inspect(dir, &keeper.path)? != *keeper
        || inspect(dir, &item.path)? != *item
        || !same_bytes(dir, &keeper.path, &item.path)?
    {
        return Err(store::error("storage plan revision changed"));
    }
    let (parent, leaf) = parent(dir, &item.path)?;
    if parent.metadata()?.dev() != trash.files.metadata()?.dev() {
        return Err(store::error(
            "recoverable same-filesystem Trash unavailable",
        ));
    }
    write_info(trash, name, &root_path.join(&item.path))?;
    if let Err(err) = rename(&parent, &leaf, &trash.files, name) {
        let _ = fs::remove_file(metadata_path(trash, name));
        return Err(err);
    }
    let staged = inspect(&trash.files, name);
    if !staged.is_ok_and(|staged| same_identity(item, &staged)) {
        if rename(&trash.files, name, &parent, &leaf).is_ok() {
            let _ = fs::remove_file(metadata_path(trash, name));
        }
        return Err(store::error(
            "file changed while being moved; review Trash before retrying",
        ));
    }
    trash.files.sync_all()?;
    trash.info.sync_all()?;
    parent.sync_all()
}

fn same_identity(original: &FileVersion, staged: &FileVersion) -> bool {
    original.revision.dev == staged.revision.dev
        && original.revision.ino == staged.revision.ino
        && original.revision.digest == staged.revision.digest
        && original.revision.bytes == staged.revision.bytes
        && original.revision.mtime_ns == staged.revision.mtime_ns
}

fn apply(
    locations: &Locations,
    db: &Db,
    id: &str,
    approval: &str,
    restore: bool,
) -> io::Result<()> {
    let _lease = store::lock(&locations.state.join("storage.lock"))?;
    let mut review: Review = store::get(db, KIND, id)?;
    if review.schema != 1 || review.hash != approval || hash(&review.plan)? != approval {
        return Err(store::error(
            "approval must match the reviewed storage plan",
        ));
    }
    if !restore && review.plan.expires_utc_ms < store::timestamp() {
        return Err(store::error("storage plan expired"));
    }
    let root = store::root(locations, &review.plan.root)?;
    let dir = root.open()?;
    let trash = trash(locations)?;
    for index in 0..review.plan.moves.len() {
        let file = &review.plan.moves[index];
        let name = entry(&review.plan, index);
        let staged = inspect(&trash.files, &name);
        if restore {
            if !matches!(
                review.journal[index],
                MoveState::Started | MoveState::Trashed | MoveState::Conflict
            ) || !staged.is_ok_and(|value| same_identity(file, &value))
            {
                continue;
            }
            let (parent, leaf) = parent(&dir, &file.path)?;
            // RENAME_NOREPLACE keeps the user's current file intact.
            rename(&trash.files, &name, &parent, &leaf)?;
            let _ = fs::remove_file(metadata_path(&trash, &name));
            parent.sync_all()?;
            review.journal[index] = MoveState::Restored;
        } else {
            if review.journal[index] == MoveState::Started
                && staged.is_ok_and(|value| same_identity(file, &value))
            {
                review.journal[index] = MoveState::Trashed;
            } else if matches!(
                review.journal[index],
                MoveState::Pending | MoveState::Conflict
            ) {
                if protected_paths(locations, &root.id)?.contains(&file.path) {
                    review.journal[index] = MoveState::Conflict;
                } else {
                    review.journal[index] = MoveState::Started;
                    store::replace(db, KIND, id, &review)?;
                    let file = &review.plan.moves[index];
                    review.journal[index] =
                        if trash_one(&dir, &root.path, &trash, &review.plan.keeper, file, &name)
                            .is_ok()
                        {
                            MoveState::Trashed
                        } else {
                            MoveState::Conflict
                        };
                }
            }
        }
        store::replace(db, KIND, id, &review)?;
    }
    print_review(&review)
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
        ["apply", id, "--approve", hash] => apply(locations, &db, id, hash, false),
        ["restore", id, "--approve", hash] => apply(locations, &db, id, hash, true),
        ["inspect", id] => {
            let review: Review = store::get(&db, KIND, id)?;
            store::root(locations, &review.plan.root)?.open()?;
            print_review(&review)
        }
        _ => Err(store::error("usage: devatlas storage review ROOT | plan ROOT KEEP MOVE... | inspect PLAN | apply|restore PLAN --approve HASH")),
    }
}

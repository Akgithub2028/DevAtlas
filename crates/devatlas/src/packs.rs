use crate::{catalog, linux};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const MANIFEST: &str = include_str!("../../../models/packs.json");
const PACK_CAP: u64 = 800_000_000;

#[derive(Clone, Deserialize, Serialize)]
struct Artifact {
    path: String,
    url: String,
    bytes: u64,
    sha256: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Pack {
    repository: String,
    revision: String,
    license: String,
    runtime: serde_json::Value,
    files: Vec<Artifact>,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct Stamp {
    len: u64,
    inode: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}

impl From<fs::Metadata> for Stamp {
    fn from(m: fs::Metadata) -> Self {
        Self {
            len: m.len(),
            inode: m.ino(),
            mtime: m.mtime(),
            mtime_ns: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        }
    }
}

fn manifest() -> &'static BTreeMap<String, Pack> {
    static PACKS: std::sync::OnceLock<BTreeMap<String, Pack>> = std::sync::OnceLock::new();
    PACKS.get_or_init(|| serde_json::from_str(MANIFEST).expect("embedded model manifest is valid"))
}

fn invalid(detail: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}

fn destination(data: &Path, name: &str, pack: &Pack) -> PathBuf {
    data.join("models").join(name).join(&pack.revision)
}

fn stamp(directory: &File, artifact: &Artifact) -> io::Result<Stamp> {
    let fd = linux::open_beneath(directory, Path::new(&artifact.path), false)?;
    let metadata = fd.metadata()?;
    if metadata.len() != artifact.bytes || !metadata.is_file() {
        return Err(invalid("pack artifact has changed"));
    }
    Ok(metadata.into())
}

pub fn path(data: &Path, name: &str) -> Option<PathBuf> {
    let pack = manifest().get(name)?;
    let path = destination(data, name, pack);
    let directory = linux::open_root(&path).ok()?;
    let marker = linux::open_beneath(&directory, Path::new("verified.json"), false).ok()?;
    let marker = linux::read_bounded(&marker, 4096).ok()?;
    let verified: Vec<Stamp> = serde_json::from_slice(&marker).ok()?;
    let current: Vec<_> = pack
        .files
        .iter()
        .map(|a| stamp(&directory, a))
        .collect::<io::Result<_>>()
        .ok()?;
    (verified == current).then_some(path)
}

pub fn status(data: &Path) -> serde_json::Value {
    let packs: Vec<_> = manifest()
        .iter()
        .map(|(name, pack)| {
            let state = if path(data, name).is_some() {
                "available"
            } else if destination(data, name, pack).exists() {
                "changed"
            } else {
                "missing"
            };
            serde_json::json!({
                "name": name, "state": state, "revision": pack.revision,
                "license": pack.license, "bytes": pack.files.iter().map(|f| f.bytes).sum::<u64>(),
                "files": pack.files, "runtime": pack.runtime,
            })
        })
        .collect();
    serde_json::json!({"cap": PACK_CAP, "packs": packs})
}

struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn install(data: &Path, name: &str, source: &Path) -> io::Result<()> {
    let pack = manifest()
        .get(name)
        .ok_or_else(|| invalid("unknown CPU pack"))?;
    let store = data.join("models");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&store)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(0o400000)
        .open(store.join("install.lock"))?;
    if unsafe { linux::flock(lock.as_raw_fd(), 2) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if path(data, name).is_some() {
        return Ok(());
    }
    let size: u64 = pack.files.iter().map(|a| a.bytes).sum();
    if linux::directory_bytes(&store).saturating_add(size) > PACK_CAP
        || linux::space(&store) < catalog::FREE_BYTES + size
    {
        return Err(io::Error::other("CPU model pool exceeds its disk budget"));
    }
    let source = linux::open_root(source)?;
    let temporary = store.join(format!(".install-{}", catalog::random_id()?));
    fs::DirBuilder::new().mode(0o700).create(&temporary)?;
    let staging = Staging(temporary);
    for artifact in &pack.files {
        let relative = Path::new(&artifact.path);
        let source = linux::open_beneath(&source, relative, false)?;
        let source = linux::readable(&source)?;
        let target = staging.0.join(relative);
        fs::create_dir_all(target.parent().expect("artifact parent"))?;
        let mut target = OpenOptions::new()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(&target)?;
        let mut digest = Sha256::new();
        let mut count = 0;
        let mut input = source.take(artifact.bytes + 1);
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let block = &buffer[..read];
            digest.update(block);
            count += read as u64;
            target.write_all(block)?;
        }
        if count != artifact.bytes || linux::hex(&digest.finalize()) != artifact.sha256 {
            return Err(invalid(
                "CPU pack artifact SHA-256 or byte length does not match",
            ));
        }
        target.sync_all()?;
    }
    crate::inference::verify_staged(data, name, &staging.0)
        .map_err(|_| invalid("CPU model failed the staged runtime check"))?;
    let verified: Vec<_> = {
        let directory = linux::open_root(&staging.0)?;
        pack.files
            .iter()
            .map(|file| stamp(&directory, file))
            .collect::<io::Result<_>>()?
    };
    let mut marker = File::create_new(staging.0.join("verified.json"))?;
    serde_json::to_writer(&mut marker, &verified)?;
    marker.sync_all()?;
    File::open(&staging.0)?.sync_all()?;
    let installed = destination(data, name, pack);
    let parent = installed.parent().expect("pack directory");
    fs::create_dir_all(parent)?;
    if installed.exists() {
        // Exchange the directories atomically. The staging guard removes the
        // unusable prior installation after the new installation is durable.
        linux::exchange(&staging.0, &installed)?;
    } else {
        fs::rename(&staging.0, &installed)?;
    }
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub(crate) fn fingerprint(data: &Path, name: &str) -> Option<i64> {
    let pack = manifest().get(name)?;
    path(data, name)?;
    let digest = linux::digest(pack.revision.as_bytes());
    Some(i64::from_le_bytes(digest[..8].try_into().unwrap()))
}

pub fn probe(data: &Path, name: &str, text: &str) -> io::Result<serde_json::Value> {
    use crate::inference::{self, Space};
    let mode = match name {
        "minilm" => Space::Text,
        "clip" => Space::Clip,
        _ => return Err(invalid("probe accepts minilm or clip")),
    };
    if text.len() > 3072 {
        return Err(invalid("probe text exceeds 3072 bytes"));
    }
    let output = inference::text(
        data,
        mode,
        &[text.to_owned()],
        std::time::Duration::from_secs(9),
        || false,
    )
    .map_err(|error| io::Error::other(format!("CPU encoder probe failed ({error:?})")))?;
    Ok(
        serde_json::json!({"vector": output.vectors.into_iter().next(), "truncated": output.truncated[0]}),
    )
}

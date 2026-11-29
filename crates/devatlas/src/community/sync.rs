use super::{
    store,
    sync_crypto::{
        Device, DeviceRecord, EncryptedObject, Membership, MembershipChange, ObjectHeader,
        PublicDevice, Recovery,
    },
    tools, vault,
};
use crate::{catalog, ipc::Locations};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::Command,
};

const HISTORY_LIMIT: usize = 4 * 1024 * 1024;
const MAX_REVISIONS: usize = 256;
const MAX_OBJECT: usize = 64 * 1024 * 1024;
const MAX_SEALED: usize = (MAX_OBJECT + 16).div_ceil(3) * 4 + 8192;

fn read<T: DeserializeOwned>(input: impl Read, maximum: usize) -> io::Result<T> {
    let bytes = bounded(input, maximum)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn bounded(input: impl Read, maximum: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(maximum as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(store::error("sync input exceeds configured bounds"));
    }
    Ok(bytes)
}

pub(super) fn private_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(store::error("invalid sync file"));
    }
    Ok(file)
}

pub(super) fn publish(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let staging = parent.join(format!(".devatlas-sync-{}", catalog::random_id()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staging)?;
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        if replace {
            fs::rename(&staging, path)?;
        } else {
            fs::hard_link(&staging, path)?;
        }
        File::open(parent)?.sync_all()
    })();
    if !replace || result.is_err() {
        let _ = fs::remove_file(staging);
    }
    result
}

fn secret(verb: &str, slot: &str) -> Command {
    let mut command = Command::new(vault::secret_tool());
    command.arg(verb);
    if verb == "store" {
        command.arg("--label=DevAtlas device encryption and signing keys");
    }
    command.args([
        "application",
        "io.github.devatlas.DevAtlas",
        "sync-device-slot",
        slot,
    ]);
    command
}

fn device_path(locations: &Locations) -> std::path::PathBuf {
    locations.config.join("sync-device-slot")
}

pub(super) fn load_device(locations: &Locations) -> io::Result<Device> {
    let bytes = bounded(private_file(&device_path(locations))?, 32)?;
    let slot = std::str::from_utf8(&bytes)
        .ok()
        .filter(|slot| store::id(slot))
        .ok_or_else(|| store::error("sync device identity is invalid"))?;
    let output = tools::bounded(&mut secret("lookup", slot), 25, 4096)?;
    if !output.status.success() {
        return Err(store::error(
            "device keys are unavailable in Secret Service",
        ));
    }
    let record: DeviceRecord =
        serde_json::from_slice(&output.bytes).map_err(|_| store::error("invalid device keys"))?;
    Device::from_record(&record)
}

fn install_device(locations: &Locations, device: &Device) -> io::Result<()> {
    let path = device_path(locations);
    if path.exists() {
        return Err(store::error(
            "this installation already holds a device identity",
        ));
    }
    let slot = catalog::random_id()?;
    let output = tools::exchange(
        &mut secret("store", &slot),
        25,
        512,
        Some(serde_json::to_vec(&device.record())?),
    )?;
    if !output.status.success() {
        return Err(store::error(
            "Secret Service could not store the device keys",
        ));
    }
    if let Err(error) = publish(&path, slot.as_bytes(), false) {
        if !path.exists() {
            let _ = tools::bounded(&mut secret("clear", &slot), 10, 512);
        }
        return Err(error);
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct History {
    pub fingerprint: String,
    pub epochs: Vec<Membership>,
}

impl History {
    pub(super) fn check(&self) -> io::Result<()> {
        if self.epochs.is_empty() || self.epochs.len() > MAX_REVISIONS {
            return Err(store::error("invalid collection history length"));
        }
        let mut prior = None;
        for epoch in &self.epochs {
            epoch.verify(prior, &self.fingerprint)?;
            prior = Some(epoch);
        }
        Ok(())
    }

    pub(super) fn head(&self) -> &Membership {
        self.epochs.last().expect("validated history")
    }

    fn path(locations: &Locations, id: &str) -> io::Result<std::path::PathBuf> {
        if !store::id(id) {
            return Err(store::error("invalid collection ID"));
        }
        Ok(locations.config.join(format!("sync-collection-{id}.json")))
    }

    pub(super) fn load(locations: &Locations, id: &str) -> io::Result<Self> {
        let history: Self = read(private_file(&Self::path(locations, id)?)?, HISTORY_LIMIT)?;
        history.check()?;
        if history.head().body.collection != id {
            return Err(store::error(
                "collection history was stored under a different ID",
            ));
        }
        Ok(history)
    }

    fn save(&self, locations: &Locations, replace: bool) -> io::Result<()> {
        self.check()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > HISTORY_LIMIT {
            return Err(store::error("collection history exceeds its size limit"));
        }
        publish(
            &Self::path(locations, &self.head().body.collection)?,
            &bytes,
            replace,
        )
    }

    fn accept(&self, locations: &Locations, device: &Device, fingerprint: &str) -> io::Result<()> {
        if self.fingerprint != fingerprint {
            return Err(store::error(
                "collection fingerprint differs from the independently verified value",
            ));
        }
        self.check()?;
        self.head().unwrap(device)?;
        let id = &self.head().body.collection;
        let previous = match Self::load(locations, id) {
            Ok(history) => Some(history),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(previous) = &previous {
            if self.epochs.len() < previous.epochs.len() {
                return Err(store::error("membership history is stale"));
            }
            for (existing, incoming) in previous.epochs.iter().zip(&self.epochs) {
                if existing.digest()? != incoming.digest()? {
                    return Err(store::error(
                        "membership history diverges from the installed history",
                    ));
                }
            }
        }
        self.save(locations, previous.is_some())
    }
}

fn description(device: &Device) -> io::Result<serde_json::Value> {
    Ok(
        serde_json::json!({"id": device.public.id()?, "fingerprint": device.public.fingerprint()?, "public": device.public}),
    )
}

pub(super) fn seal_bytes(
    locations: &Locations,
    collection: &str,
    object: &str,
    revision: &str,
    parent: Option<&str>,
    bytes: &[u8],
) -> io::Result<EncryptedObject> {
    seal_revision(
        locations, collection, object, revision, parent, bytes, false,
    )
}

fn seal_revision(
    locations: &Locations,
    collection: &str,
    object: &str,
    revision: &str,
    parent: Option<&str>,
    bytes: &[u8],
    tombstone: bool,
) -> io::Result<EncryptedObject> {
    let history = History::load(locations, collection)?;
    let device = load_device(locations)?;
    let head = history.head();
    let key = head.unwrap(&device)?;
    let header = ObjectHeader {
        collection: collection.into(),
        epoch: head.body.epoch,
        origin: device.public.id()?,
        object: object.into(),
        revision: revision.into(),
        parent: parent.map(str::to_owned),
        tombstone,
    };
    EncryptedObject::encrypt(&device, head, &key, header, bytes)
}

pub(super) fn open_bytes(
    locations: &Locations,
    collection: &str,
    object: &EncryptedObject,
) -> io::Result<Vec<u8>> {
    let history = History::load(locations, collection)?;
    let device = load_device(locations)?;
    let epoch = history
        .epochs
        .iter()
        .find(|epoch| epoch.body.epoch == object.header.epoch)
        .ok_or_else(|| store::error("encrypted object belongs to an untrusted epoch"))?;
    let key = epoch.unwrap(&device)?;
    object.decrypt(epoch, &key)
}

pub(super) fn validate_pending(
    locations: &Locations,
    collection: &str,
    object: &EncryptedObject,
) -> io::Result<()> {
    let history = History::load(locations, collection)?;
    let device = load_device(locations)?;
    let head = history.head();
    if object.header.origin != device.public.id()? || object.header.epoch != head.body.epoch {
        return Err(store::error(
            "queued revision was not signed by this device in the current epoch",
        ));
    }
    let key = head.unwrap(&device)?;
    object.decrypt(head, &key).map(|_| ())
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    locations.prepare()?;
    let _lock = store::lock(&locations.state.join("sync.lock"))?;
    let values = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid encrypted sync argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    match values.as_slice() {
        ["device", "init"] => {
            let device = Device::new()?;
            install_device(locations, &device)?;
            store::print(&description(&device)?)
        }
        ["device", "show"] => store::print(&description(&load_device(locations)?)?),
        ["membership", "create"] => {
            let device = load_device(locations)?;
            let (epoch, _) = Membership::create(&device, catalog::random_id()?)?;
            let history = History { fingerprint: device.public.fingerprint()?, epochs: vec![epoch] };
            history.save(locations, false)?;
            store::print(&history)
        }
        ["membership", "show", id] => store::print(&History::load(locations, id)?),
        ["membership", "enroll" | "revoke", id, value] => {
            let mut history = History::load(locations, id)?;
            let device = load_device(locations)?;
            let action = if values[1] == "enroll" {
                let public: PublicDevice = read(io::stdin().lock(), 4096)?;
                MembershipChange::Enroll { public, fingerprint: (*value).into() }
            } else { MembershipChange::Revoke((*value).into()) };
            let (next, _) = history.head().advance(&device, action)?;
            history.epochs.push(next);
            history.save(locations, true)?;
            store::print(&history)
        }
        ["membership", "accept", fingerprint] => {
            let history: History = read(io::stdin().lock(), HISTORY_LIMIT)?;
            history.accept(locations, &load_device(locations)?, fingerprint)?;
            store::print(&serde_json::json!({"collection": history.head().body.collection, "epoch": history.head().body.epoch}))
        }
        ["seal", collection, object, revision, parent @ ..] if parent.len() <= 1 => {
            let bytes = bounded(io::stdin().lock(), MAX_OBJECT)?;
            store::print(&seal_bytes(locations, collection, object, revision, parent.first().copied(), &bytes)?)
        }
        ["open", collection] => {
            let object: EncryptedObject = read(io::stdin().lock(), MAX_SEALED)?;
            io::stdout().lock().write_all(&open_bytes(locations, collection, &object)?)
        }
        ["tombstone", collection, object, revision, parent] =>
            store::print(&seal_revision(locations, collection, object, revision, Some(parent), &[], true)?),
        ["outbox", "enqueue", collection] => super::sync_outbox::enqueue(locations, collection, read(io::stdin().lock(), MAX_SEALED)?),
        ["outbox", "list", collection] => super::sync_outbox::list(locations, collection),
        ["outbox", "deliver", collection, object, revision, directory] =>
            super::sync_outbox::deliver(locations, collection, object, revision, Path::new(directory)),
        ["cloud", args @ ..] => super::sync_hosted::command(locations, args),
        ["recovery", "export", destination] => {
            let device = load_device(locations)?;
            let (recovery, key) = Recovery::export(&device)?;
            publish(Path::new(destination), &serde_json::to_vec(&recovery)?, false)?;
            store::print(&serde_json::json!({"fingerprint": device.public.fingerprint()?,
                "recovery_key": URL_SAFE_NO_PAD.encode(key.0)}))
        }
        ["recovery", "import", source] => {
            let recovery: Recovery = read(private_file(Path::new(source))?, 8192)?;
            let bytes = bounded(io::stdin().lock(), 128)?;
            let key = std::str::from_utf8(&bytes).map_err(|_| store::error("invalid recovery key"))?;
            let device = recovery.open(key.trim())?;
            install_device(locations, &device)?;
            store::print(&description(&device)?)
        }
        _ => Err(store::error("usage: devatlas sync device init|show | membership create|show|enroll|revoke|accept | seal COLLECTION OBJECT REVISION [PARENT] | open COLLECTION | outbox enqueue|list|deliver | recovery export|import FILE")),
    }
}

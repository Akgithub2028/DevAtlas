use super::{
    account::Authorized,
    backup,
    control_protocol::{self as protocol, Cursor, Entry, Grant, Intent, Page, Signed, Version},
    store,
    sync::{self, History},
    sync_crypto::{Device, EncryptedObject},
    sync_outbox,
};
use crate::ipc::Locations;
use openidconnect::reqwest::Method;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, Write};

struct Connection<'a> {
    locations: &'a Locations,
    collection: &'a str,
    api: Authorized,
    device: Device,
}

#[derive(Deserialize)]
struct Upload {
    entry: Option<Entry>,
    upload: Option<Grant>,
}

#[derive(Deserialize)]
struct Download {
    entry: Entry,
    download: Grant,
}

impl<'a> Connection<'a> {
    fn new(locations: &'a Locations, collection: &'a str) -> io::Result<Self> {
        if !protocol::valid_id(collection) {
            return Err(store::error("invalid encrypted collection"));
        }
        Ok(Self {
            locations,
            collection,
            api: Authorized::from_locations(locations)?,
            device: sync::load_device(locations)?,
        })
    }

    fn request<T: Serialize, R: DeserializeOwned>(
        &self,
        operation: &str,
        body: T,
        limit: usize,
    ) -> io::Result<R> {
        let request = Signed::new(
            &self.device,
            &self.api.subject,
            operation,
            self.collection,
            body,
        )?;
        self.api.request(
            &format!("/v1/sync/{}/{operation}", self.collection),
            Method::POST,
            Some(serde_json::to_vec(&request)?),
            limit,
        )
    }

    fn membership(&self) -> io::Result<()> {
        let body = serde_json::to_value(History::load(self.locations, self.collection)?)?;
        let result: serde_json::Value = self.request("membership", body, 4096)?;
        store::print(&result)
    }

    fn upload(&self, version: Version) -> io::Result<()> {
        let Some(bytes) = sync_outbox::pending(self.locations, self.collection, &version)? else {
            return store::print(&serde_json::json!({"sent":true,"revision":version.revision}));
        };
        let encrypted: EncryptedObject = serde_json::from_slice(&bytes)?;
        sync::validate_pending(self.locations, self.collection, &encrypted)?;
        let intent = Intent {
            version: version.clone(),
            parent: encrypted.header.parent,
            epoch: encrypted.header.epoch,
            bytes: bytes.len() as u64,
            sha256: sync_outbox::checksum(&bytes),
            tombstone: encrypted.header.tombstone,
        };
        let issued: Upload = self.request("intent", &intent, 32768)?;
        let entry = match (issued.entry, issued.upload) {
            (Some(entry), None) => entry,
            (None, Some(grant)) => {
                let status = self
                    .api
                    .storage_request(&grant, Method::PUT)?
                    .body(bytes)
                    .send()
                    .map_err(|_| {
                        store::error("encrypted upload interrupted; revision remains queued")
                    })?
                    .status();
                if !status.is_success() && status.as_u16() != 412 {
                    return Err(store::error(
                        "encrypted upload rejected; revision remains queued",
                    ));
                }
                self.request("finalize", version, 8192)?
            }
            _ => return Err(store::error("invalid upload authorization")),
        };
        if entry.intent != intent || entry.origin != self.device.public.id()? {
            return Err(store::error(
                "upload receipt does not match the approved revision",
            ));
        }
        sync_outbox::confirm(self.locations, self.collection, &entry)?;
        store::print(&entry)
    }

    fn download(&self, version: &Version, limit: usize) -> io::Result<(Entry, Vec<u8>)> {
        if !version.valid() {
            return Err(store::error("invalid revision ID"));
        }
        let response: Download = self.request("fetch", version, 32768)?;
        let entry = response.entry;
        if entry.cursor <= 0
            || entry.intent.version != *version
            || entry.intent.bytes > limit as u64
            || !entry.intent.valid()
        {
            return Err(store::error(
                "download exceeds the requested scope or quota",
            ));
        }
        let source = self
            .api
            .storage_request(&response.download, Method::GET)?
            .send()
            .map_err(|_| store::error("encrypted download interrupted"))?;
        if !source.status().is_success() {
            return Err(store::error("encrypted download rejected"));
        }
        let bytes = sync::bounded(source, entry.intent.bytes as usize)?;
        if bytes.len() as u64 != entry.intent.bytes
            || sync_outbox::checksum(&bytes) != entry.intent.sha256
        {
            return Err(store::error(
                "downloaded ciphertext failed size or checksum verification",
            ));
        }
        let envelope: EncryptedObject = serde_json::from_slice(&bytes)?;
        if envelope.header.object != version.object
            || envelope.header.revision != version.revision
            || envelope.header.origin != entry.origin
            || envelope.header.epoch != entry.intent.epoch
            || envelope.header.parent != entry.intent.parent
            || envelope.header.tombstone != entry.intent.tombstone
        {
            return Err(store::error(
                "downloaded ciphertext has a different signed scope",
            ));
        }
        sync::open_bytes(self.locations, self.collection, &envelope)?;
        Ok((entry, bytes))
    }

    fn restore(&self, root: &str, logical: &str, version: &Version) -> io::Result<()> {
        let (entry, bytes) = self.download(
            version,
            (backup::MAX_SNAPSHOT_BYTES + 16).div_ceil(3) * 4 + 8192,
        )?;
        if entry.intent.tombstone {
            return Err(store::error("this revision is a signed deletion marker"));
        }
        let result = backup::recover_from(
            self.locations,
            root,
            logical,
            self.collection,
            backup::MAX_SNAPSHOT_BYTES,
            bytes.as_slice(),
        )?;
        store::print(&result)
    }

    fn reconcile(&self, root: &str, logical: &str, reset: bool) -> io::Result<()> {
        let digest = blake3::hash(&serde_json::to_vec(&(
            &self.api.subject,
            self.collection,
            root,
            logical,
        ))?)
        .to_hex();
        let path = self.locations.config.join(format!("sync-cursor-{digest}"));
        let prior = match sync::private_file(&path) {
            Ok(file) => serde_json::from_slice::<Cursor>(&sync::bounded(file, 256)?)?.cursor,
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error),
        };
        let mut cursor = if reset { 0 } else { prior };
        let batch: Vec<Entry> = self.request(
            "manifest",
            Page {
                after: cursor,
                limit: 20,
            },
            256 * 1024,
        )?;
        let mut applied = Vec::new();
        for listed in batch {
            if listed.cursor <= cursor {
                return Err(store::error("manifest cursors are not ordered"));
            }
            let limit = (backup::MAX_SNAPSHOT_BYTES + 16).div_ceil(3) * 4 + 8192;
            let (entry, bytes) = self.download(&listed.intent.version, limit)?;
            if entry.cursor != listed.cursor
                || entry.intent != listed.intent
                || entry.origin != listed.origin
            {
                return Err(store::error(
                    "download differs from the listed manifest revision",
                ));
            }
            if entry.intent.tombstone {
                let marker = self.locations.state.join(format!(
                    "sync-tombstone-{}-{}",
                    self.collection, entry.intent.version.revision
                ));
                sync::publish(&marker, &bytes, true)?;
            } else {
                applied.push(backup::recover_from(
                    self.locations,
                    root,
                    logical,
                    self.collection,
                    backup::MAX_SNAPSHOT_BYTES,
                    bytes.as_slice(),
                )?);
            }
            // Imports are idempotent. A lost reply leaves this revision eligible for a safe repeat.
            let acknowledged: Cursor = self.request(
                "ack",
                Cursor {
                    cursor: entry.cursor,
                },
                8192,
            )?;
            if acknowledged.cursor < entry.cursor {
                return Err(store::error("invalid manifest acknowledgment"));
            }
            cursor = entry.cursor;
            sync::publish(&path, &serde_json::to_vec(&Cursor { cursor })?, true)?;
        }
        store::print(&serde_json::json!({"cursor":cursor,"applied":applied}))
    }
}

pub(super) fn command(locations: &Locations, args: &[&str]) -> io::Result<()> {
    let [action, collection, rest @ ..] = args else {
        return Err(store::error("expected cloud action and collection"));
    };
    let connection = Connection::new(locations, collection)?;
    let version = |object: &str, revision: &str| Version {
        object: object.into(),
        revision: revision.into(),
    };
    match (*action, rest) {
        ("membership", []) => connection.membership(),
        ("upload", [object, revision]) => connection.upload(version(object, revision)),
        ("fetch", [object, revision]) => {
            let (_, bytes) = connection.download(&version(object, revision), protocol::MAX_ENVELOPE)?;
            io::stdout().lock().write_all(&bytes)
        }
        ("restore", [root, logical, object, revision]) => connection.restore(root, logical, &version(object, revision)),
        ("list", [after]) => {
            let after = after.parse().map_err(|_| store::error("invalid manifest cursor"))?;
            let result: Vec<Entry> = connection.request("manifest", Page { after, limit: 100 }, 256 * 1024)?;
            store::print(&result)
        }
        ("heads", [object]) if protocol::valid_id(object) => {
            let result: Vec<Entry> = connection.request("heads", *object, 256 * 1024)?;
            store::print(&result)
        }
        ("reconcile", [root, logical, reset @ ..]) if reset.is_empty() || *reset == ["--reset"] =>
            connection.reconcile(root, logical, !reset.is_empty()),
        _ => Err(store::error("usage: devatlas sync cloud membership COLLECTION | upload COLLECTION OBJECT REVISION | fetch COLLECTION OBJECT REVISION | restore COLLECTION ROOT LOGICAL OBJECT REVISION | list COLLECTION AFTER")),
    }
}

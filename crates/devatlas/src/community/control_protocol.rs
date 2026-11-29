//! Wire types and public-key validation shared by the desktop and control service.
use super::{
    store,
    sync::History,
    sync_crypto::{Device, EncryptedObject},
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    time::{SystemTime, UNIX_EPOCH},
};

pub const MAX_ENVELOPE: usize = ((64 * 1024 * 1024 + 16_usize).div_ceil(3)) * 4 + 8192;
pub const MAX_HISTORY: usize = 4 * 1024 * 1024;

pub fn valid_id(value: &str) -> bool {
    store::id(value)
}

pub fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub object: String,
    pub revision: String,
}

impl Version {
    pub fn valid(&self) -> bool {
        valid_id(&self.object) && valid_id(&self.revision)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub version: Version,
    pub epoch: u64,
    pub parent: Option<String>,
    pub bytes: u64,
    pub sha256: String,
    #[serde(default)]
    pub tombstone: bool,
}

impl Intent {
    pub fn valid(&self) -> bool {
        self.version.valid()
            && self.epoch > 0
            && self.bytes > 0
            && self.bytes <= MAX_ENVELOPE as u64
            && valid_sha256(&self.sha256)
            && self
                .parent
                .as_ref()
                .is_none_or(|id| valid_id(id) && *id != self.version.revision)
            && (!self.tombstone || self.parent.is_some())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub url: String,
    pub headers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub cursor: i64,
    pub origin: String,
    pub intent: Intent,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub after: i64,
    pub limit: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub cursor: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed<T> {
    pub body: T,
    pub device: String,
    pub issued: u64,
    pub nonce: String,
    pub signature: String,
}

fn now() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs())
}

impl<T: Serialize> Signed<T> {
    pub(super) fn new(
        device: &Device,
        account: &str,
        operation: &str,
        collection: &str,
        body: T,
    ) -> io::Result<Self> {
        let mut request = Self {
            body,
            device: device.public.id()?,
            issued: now()?,
            nonce: crate::catalog::random_id()?,
            signature: String::new(),
        };
        request.signature = device.sign(&request.canonical(account, operation, collection)?)?;
        Ok(request)
    }

    fn canonical(&self, account: &str, operation: &str, collection: &str) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "DevAtlas hosted sync v1",
            account,
            operation,
            collection,
            &self.device,
            self.issued,
            &self.nonce,
            &self.body,
        ))?)
    }
}

pub struct TrustedHistory(History);

impl TrustedHistory {
    pub fn read(value: serde_json::Value, collection: &str) -> io::Result<Self> {
        let history: History = serde_json::from_value(value)?;
        history.check()?;
        if history.head().body.collection != collection {
            return Err(store::error("wrong collection membership"));
        }
        Ok(Self(history))
    }

    pub fn epoch(&self) -> u64 {
        self.0.head().body.epoch
    }

    pub fn require_successor(&self, prior: &Self) -> io::Result<()> {
        if self.0.epochs.len() != prior.0.epochs.len() + 1 {
            return Err(store::error("membership changed concurrently"));
        }
        for (next, existing) in self.0.epochs.iter().zip(&prior.0.epochs) {
            if next.digest()? != existing.digest()? {
                return Err(store::error("membership history diverges"));
            }
        }
        Ok(())
    }

    pub fn authenticate<T: Serialize>(
        &self,
        account: &str,
        operation: &str,
        collection: &str,
        request: &Signed<T>,
    ) -> io::Result<()> {
        if now()?.abs_diff(request.issued) > 120 || !valid_id(&request.nonce) {
            return Err(store::error("expired or invalid device proof"));
        }
        let public = self
            .0
            .head()
            .body
            .devices
            .get(&request.device)
            .ok_or_else(|| store::error("device is outside the current membership"))?;
        public.verify(
            &request.canonical(account, operation, collection)?,
            &request.signature,
        )
    }

    pub fn verify_envelope(&self, entry: &Entry, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() as u64 != entry.intent.bytes || bytes.len() > MAX_ENVELOPE {
            return Err(store::error("wrong ciphertext length"));
        }
        let object: EncryptedObject = serde_json::from_slice(bytes)?;
        if object.header.origin != entry.origin
            || object.header.epoch != entry.intent.epoch
            || object.header.object != entry.intent.version.object
            || object.header.revision != entry.intent.version.revision
            || object.header.parent != entry.intent.parent
            || object.header.tombstone != entry.intent.tombstone
        {
            return Err(store::error("object does not match the intent"));
        }
        object.verify_ciphertext(self.0.head()).map(|_| ())
    }
}

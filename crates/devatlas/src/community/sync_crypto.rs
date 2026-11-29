use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ffi::c_void, io, ptr, sync::OnceLock};

use super::store;

type Buffer = *mut u8;
type Input = *const u8;
type Len = libc::c_ulonglong;
type ResultCode = libc::c_int;

// Load libsodium only when the opt-in sync functionality is used. Community
// search and workspace restoration do not require the shared library.
struct Sodium {
    random: unsafe extern "C" fn(Buffer, usize),
    wipe: unsafe extern "C" fn(Buffer, usize),
    sign_pair: unsafe extern "C" fn(Buffer, Buffer) -> ResultCode,
    box_pair: unsafe extern "C" fn(Buffer, Buffer) -> ResultCode,
    sign: unsafe extern "C" fn(Buffer, *mut Len, Input, Len, Input) -> ResultCode,
    verify: unsafe extern "C" fn(Input, Input, Len, Input) -> ResultCode,
    seal: unsafe extern "C" fn(Buffer, Input, Len, Input) -> ResultCode,
    unseal: unsafe extern "C" fn(Buffer, Input, Len, Input, Input) -> ResultCode,
    encrypt: unsafe extern "C" fn(
        Buffer,
        *mut Len,
        Input,
        Len,
        Input,
        Len,
        Input,
        Input,
        Input,
    ) -> ResultCode,
    decrypt: unsafe extern "C" fn(
        Buffer,
        *mut Len,
        Buffer,
        Input,
        Len,
        Input,
        Len,
        Input,
        Input,
    ) -> ResultCode,
}

fn load() -> Option<Sodium> {
    for name in [c"libsodium.so.26", c"libsodium.so.23", c"libsodium.so"] {
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            continue;
        }
        let read = |symbol: &std::ffi::CStr| -> Option<*mut c_void> {
            let pointer = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
            (!pointer.is_null()).then_some(pointer)
        };
        macro_rules! symbol {
            ($name:literal, $signature:ty) => {{
                let pointer = read($name)?;
                unsafe { std::mem::transmute::<*mut c_void, $signature>(pointer) }
            }};
        }
        let found = (|| {
            let init = symbol!(c"sodium_init", unsafe extern "C" fn() -> ResultCode);
            if unsafe { init() } < 0 {
                return None;
            }
            Some(Sodium {
                random: symbol!(c"randombytes_buf", unsafe extern "C" fn(Buffer, usize)),
                wipe: symbol!(c"sodium_memzero", unsafe extern "C" fn(Buffer, usize)),
                sign_pair: symbol!(
                    c"crypto_sign_keypair",
                    unsafe extern "C" fn(Buffer, Buffer) -> ResultCode
                ),
                box_pair: symbol!(
                    c"crypto_box_keypair",
                    unsafe extern "C" fn(Buffer, Buffer) -> ResultCode
                ),
                sign: symbol!(
                    c"crypto_sign_detached",
                    unsafe extern "C" fn(Buffer, *mut Len, Input, Len, Input) -> ResultCode
                ),
                verify: symbol!(
                    c"crypto_sign_verify_detached",
                    unsafe extern "C" fn(Input, Input, Len, Input) -> ResultCode
                ),
                seal: symbol!(
                    c"crypto_box_seal",
                    unsafe extern "C" fn(Buffer, Input, Len, Input) -> ResultCode
                ),
                unseal: symbol!(
                    c"crypto_box_seal_open",
                    unsafe extern "C" fn(Buffer, Input, Len, Input, Input) -> ResultCode
                ),
                encrypt: symbol!(
                    c"crypto_aead_xchacha20poly1305_ietf_encrypt",
                    unsafe extern "C" fn(
                        Buffer,
                        *mut Len,
                        Input,
                        Len,
                        Input,
                        Len,
                        Input,
                        Input,
                        Input,
                    ) -> ResultCode
                ),
                decrypt: symbol!(
                    c"crypto_aead_xchacha20poly1305_ietf_decrypt",
                    unsafe extern "C" fn(
                        Buffer,
                        *mut Len,
                        Buffer,
                        Input,
                        Len,
                        Input,
                        Len,
                        Input,
                        Input,
                    ) -> ResultCode
                ),
            })
        })();
        if found.is_some() {
            return found;
        }
        unsafe { libc::dlclose(handle) };
    }
    None
}

fn sodium() -> io::Result<&'static Sodium> {
    static RUNTIME: OnceLock<Option<Sodium>> = OnceLock::new();
    RUNTIME
        .get_or_init(load)
        .as_ref()
        .ok_or_else(|| store::error("libsodium is required for encrypted sync"))
}

fn checked(code: ResultCode) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(store::error("encrypted sync authentication failed"))
    }
}

pub(super) struct Secret<const N: usize>(pub [u8; N]);

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        if let Ok(sodium) = sodium() {
            unsafe { (sodium.wipe)(self.0.as_mut_ptr(), N) };
        }
    }
}

impl<const N: usize> Secret<N> {
    pub fn random() -> io::Result<Self> {
        let mut result = Self([0; N]);
        unsafe { (sodium()?.random)(result.0.as_mut_ptr(), N) };
        Ok(result)
    }
}

fn open_bytes<const N: usize>(value: &str) -> io::Result<[u8; N]> {
    let mut data = [0; N];
    let count = URL_SAFE_NO_PAD
        .decode_slice(value, &mut data)
        .map_err(|_| store::error("invalid encrypted sync field encoding"))?;
    if count != N {
        return Err(store::error("invalid encrypted sync field length"));
    }
    Ok(data)
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct PublicDevice {
    pub signing: String,
    pub boxing: String,
}

impl PublicDevice {
    pub fn fingerprint(&self) -> io::Result<String> {
        let signing: [u8; 32] = open_bytes(&self.signing)?;
        let boxing: [u8; 32] = open_bytes(&self.boxing)?;
        let mut hash = blake3::Hasher::new_derive_key("DevAtlas paired device fingerprint v1");
        hash.update(&signing).update(&boxing);
        Ok(hash.finalize().to_hex().to_string())
    }

    pub fn id(&self) -> io::Result<String> {
        Ok(self.fingerprint()?[..32].into())
    }

    pub(super) fn verify(&self, message: &[u8], signature: &str) -> io::Result<()> {
        let public: [u8; 32] = open_bytes(&self.signing)?;
        let signature: [u8; 64] = open_bytes(signature)?;
        checked(unsafe {
            (sodium()?.verify)(
                signature.as_ptr(),
                message.as_ptr(),
                message.len() as Len,
                public.as_ptr(),
            )
        })
    }
}

pub(super) struct Device {
    pub public: PublicDevice,
    pub signing: Secret<64>,
    pub boxing: Secret<32>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeviceRecord {
    public: PublicDevice,
    signing: String,
    boxing: String,
}

impl Drop for DeviceRecord {
    fn drop(&mut self) {
        if let Ok(sodium) = sodium() {
            unsafe {
                (sodium.wipe)(self.signing.as_mut_ptr(), self.signing.len());
                (sodium.wipe)(self.boxing.as_mut_ptr(), self.boxing.len());
            }
        }
    }
}

impl Device {
    pub fn new() -> io::Result<Self> {
        let mut signing_secret = Secret([0; 64]);
        let mut boxing_secret = Secret([0; 32]);
        let mut signing = [0u8; 32];
        let mut boxing = [0u8; 32];
        let sodium = sodium()?;
        checked(unsafe {
            (sodium.sign_pair)(signing.as_mut_ptr(), signing_secret.0.as_mut_ptr())
        })?;
        checked(unsafe { (sodium.box_pair)(boxing.as_mut_ptr(), boxing_secret.0.as_mut_ptr()) })?;
        Ok(Self {
            public: PublicDevice {
                signing: URL_SAFE_NO_PAD.encode(signing),
                boxing: URL_SAFE_NO_PAD.encode(boxing),
            },
            signing: signing_secret,
            boxing: boxing_secret,
        })
    }

    pub(super) fn sign(&self, input: &[u8]) -> io::Result<String> {
        let mut signature = [0; 64];
        checked(unsafe {
            (sodium()?.sign)(
                signature.as_mut_ptr(),
                ptr::null_mut(),
                input.as_ptr(),
                input.len() as Len,
                self.signing.0.as_ptr(),
            )
        })?;
        Ok(URL_SAFE_NO_PAD.encode(signature))
    }

    pub fn record(&self) -> DeviceRecord {
        DeviceRecord {
            public: self.public.clone(),
            signing: URL_SAFE_NO_PAD.encode(self.signing.0),
            boxing: URL_SAFE_NO_PAD.encode(self.boxing.0),
        }
    }

    pub fn from_record(record: &DeviceRecord) -> io::Result<Self> {
        let saved = Self {
            public: record.public.clone(),
            signing: Secret(open_bytes(&record.signing)?),
            boxing: Secret(open_bytes(&record.boxing)?),
        };
        let message = b"DevAtlas device key validation v1";
        saved.public.verify(message, &saved.sign(message)?)?;
        let membership = Membership::create(&saved, "ab".repeat(16))?;
        if membership.0.unwrap(&saved)?.0 != membership.1 .0 {
            return Err(store::error("device encryption keys do not match"));
        }
        Ok(saved)
    }
}

pub(super) type CollectionKey = Secret<32>;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Membership {
    pub body: MembershipBody,
    signature: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MembershipBody {
    protocol: u32,
    pub collection: String,
    pub epoch: u64,
    previous: Option<String>,
    author: String,
    pub devices: BTreeMap<String, PublicDevice>,
    wraps: BTreeMap<String, String>,
}

impl Membership {
    fn sign(
        device: &Device,
        collection: String,
        epoch: u64,
        previous: Option<String>,
        devices: BTreeMap<String, PublicDevice>,
        key: &CollectionKey,
    ) -> io::Result<Self> {
        let author = device.public.id()?;
        if !store::id(&collection)
            || devices.is_empty()
            || devices.len() > 32
            || devices.get(&author) != Some(&device.public)
        {
            return Err(store::error("invalid encrypted sync membership"));
        }
        let mut wraps = BTreeMap::new();
        for (id, public) in &devices {
            if public.id()? != *id {
                return Err(store::error("device ID does not match its public keys"));
            }
            let recipient: [u8; 32] = open_bytes(&public.boxing)?;
            let mut encrypted = [0; 80];
            checked(unsafe {
                (sodium()?.seal)(
                    encrypted.as_mut_ptr(),
                    key.0.as_ptr(),
                    32,
                    recipient.as_ptr(),
                )
            })?;
            wraps.insert(id.clone(), URL_SAFE_NO_PAD.encode(encrypted));
        }
        let body = MembershipBody {
            protocol: 1,
            collection,
            epoch,
            previous,
            author,
            devices,
            wraps,
        };
        let signature = device.sign(&serde_json::to_vec(&body)?)?;
        Ok(Self { body, signature })
    }

    pub fn create(device: &Device, collection: String) -> io::Result<(Self, CollectionKey)> {
        let key = CollectionKey::random()?;
        let membership = Self::sign(
            device,
            collection,
            1,
            None,
            BTreeMap::from([(device.public.id()?, device.public.clone())]),
            &key,
        )?;
        Ok((membership, key))
    }

    pub fn digest(&self) -> io::Result<String> {
        Ok(blake3::hash(&serde_json::to_vec(self)?)
            .to_hex()
            .to_string())
    }

    pub fn advance(
        &self,
        device: &Device,
        change: MembershipChange,
    ) -> io::Result<(Self, CollectionKey)> {
        if self.body.devices.get(&device.public.id()?) != Some(&device.public) {
            return Err(store::error("device is outside the current membership"));
        }
        let mut devices = self.body.devices.clone();
        match change {
            MembershipChange::Enroll {
                public,
                fingerprint,
            } => {
                if public.fingerprint()? != fingerprint
                    || devices.insert(public.id()?, public).is_some()
                {
                    return Err(store::error(
                        "device fingerprint mismatch or duplicate enrollment",
                    ));
                }
            }
            MembershipChange::Revoke(id) => {
                if devices.remove(&id).is_none() {
                    return Err(store::error("unknown device"));
                }
            }
        }
        let epoch = self
            .body
            .epoch
            .checked_add(1)
            .ok_or_else(|| store::error("collection epoch exhausted"))?;
        let key = CollectionKey::random()?;
        let next = Self::sign(
            device,
            self.body.collection.clone(),
            epoch,
            Some(self.digest()?),
            devices,
            &key,
        )?;
        next.verify(Some(self), "")?;
        Ok((next, key))
    }

    pub fn verify(&self, prior: Option<&Self>, trusted_fingerprint: &str) -> io::Result<()> {
        let body = &self.body;
        let rejected = || store::error("untrusted or divergent membership history");
        if body.protocol != 1
            || !store::id(&body.collection)
            || body.devices.is_empty()
            || body.devices.len() > 32
            || body.devices.keys().ne(body.wraps.keys())
        {
            return Err(rejected());
        }
        for (id, who) in &body.devices {
            if who.id()? != *id {
                return Err(rejected());
            }
            let _: [u8; 80] = open_bytes(&body.wraps[id])?;
        }
        let author = body.devices.get(&body.author).ok_or_else(rejected)?;
        match prior {
            None if body.epoch == 1
                && body.previous.is_none()
                && body.devices.len() == 1
                && author.fingerprint()? == trusted_fingerprint => {}
            Some(prior)
                if body.collection == prior.body.collection
                    && prior.body.epoch.checked_add(1) == Some(body.epoch)
                    && body.previous.as_deref() == Some(prior.digest()?.as_str())
                    && prior.body.devices.get(&body.author) == Some(author) => {}
            _ => return Err(rejected()),
        }
        author.verify(&serde_json::to_vec(body)?, &self.signature)
    }

    pub fn unwrap(&self, device: &Device) -> io::Result<CollectionKey> {
        let id = device.public.id()?;
        let encrypted: [u8; 80] = open_bytes(
            self.body
                .wraps
                .get(&id)
                .ok_or_else(|| store::error("device does not hold this collection epoch"))?,
        )?;
        let public: [u8; 32] = open_bytes(&device.public.boxing)?;
        let mut secret = Secret([0; 32]);
        checked(unsafe {
            (sodium()?.unseal)(
                secret.0.as_mut_ptr(),
                encrypted.as_ptr(),
                80,
                public.as_ptr(),
                device.boxing.0.as_ptr(),
            )
        })?;
        Ok(secret)
    }
}

pub(super) enum MembershipChange {
    Enroll {
        public: PublicDevice,
        fingerprint: String,
    },
    Revoke(String),
}

const MAX_OBJECT: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObjectHeader {
    pub collection: String,
    pub epoch: u64,
    pub origin: String,
    pub object: String,
    pub revision: String,
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tombstone: bool,
}

impl ObjectHeader {
    fn bound(&self, membership: &Membership) -> io::Result<()> {
        if self.collection != membership.body.collection
            || self.epoch != membership.body.epoch
            || !membership.body.devices.contains_key(&self.origin)
            || !store::id(&self.object)
            || !store::id(&self.revision)
            || (self.tombstone && self.parent.is_none())
            || self
                .parent
                .as_ref()
                .is_some_and(|id| !store::id(id) || *id == self.revision)
        {
            return Err(store::error(
                "encrypted object does not match the verified collection epoch",
            ));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EncryptedObject {
    pub header: ObjectHeader,
    nonce: String,
    digest: String,
    pub ciphertext: String,
    signature: String,
}

fn crypt(
    key: &Secret<32>,
    nonce: &[u8; 24],
    additional: &[u8],
    input: &[u8],
    encrypt: bool,
) -> io::Result<Vec<u8>> {
    let sodium = sodium()?;
    let output_bytes = if encrypt {
        input.len().checked_add(16)
    } else {
        input.len().checked_sub(16)
    }
    .filter(|length| *length <= MAX_OBJECT + 16)
    .ok_or_else(|| store::error("encrypted object exceeds bounds"))?;
    let mut output = vec![0; output_bytes];
    let mut written = 0;
    let status = unsafe {
        if encrypt {
            (sodium.encrypt)(
                output.as_mut_ptr(),
                &mut written,
                input.as_ptr(),
                input.len() as Len,
                additional.as_ptr(),
                additional.len() as Len,
                ptr::null(),
                nonce.as_ptr(),
                key.0.as_ptr(),
            )
        } else {
            (sodium.decrypt)(
                output.as_mut_ptr(),
                &mut written,
                ptr::null_mut(),
                input.as_ptr(),
                input.len() as Len,
                additional.as_ptr(),
                additional.len() as Len,
                nonce.as_ptr(),
                key.0.as_ptr(),
            )
        }
    };
    checked(status)?;
    if written as usize != output_bytes {
        return Err(store::error("unexpected encrypted object size"));
    }
    Ok(output)
}

impl EncryptedObject {
    fn signed(&self) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "DevAtlas encrypted object v1",
            &self.header,
            &self.nonce,
            &self.digest,
        ))?)
    }

    pub(super) fn verify_ciphertext(&self, membership: &Membership) -> io::Result<Vec<u8>> {
        self.header.bound(membership)?;
        if self.ciphertext.len() > (MAX_OBJECT + 16).div_ceil(3) * 4 {
            return Err(store::error("encrypted object exceeds bounds"));
        }
        membership.body.devices[&self.header.origin].verify(&self.signed()?, &self.signature)?;
        let encrypted = URL_SAFE_NO_PAD
            .decode(&self.ciphertext)
            .map_err(|_| store::error("invalid ciphertext encoding"))?;
        if !(16..=MAX_OBJECT + 16).contains(&encrypted.len())
            || blake3::hash(&encrypted).to_hex().as_str() != self.digest
        {
            return Err(store::error("ciphertext size or digest mismatch"));
        }
        let _: [u8; 24] = open_bytes(&self.nonce)?;
        Ok(encrypted)
    }

    pub fn encrypt(
        device: &Device,
        membership: &Membership,
        key: &CollectionKey,
        header: ObjectHeader,
        bytes: &[u8],
    ) -> io::Result<Self> {
        header.bound(membership)?;
        if header.origin != device.public.id()? || bytes.len() > MAX_OBJECT {
            return Err(store::error(
                "encrypted object exceeds its approved scope or size",
            ));
        }
        let nonce = Secret::<24>::random()?;
        let aad = serde_json::to_vec(&("DevAtlas encrypted object v1", &header))?;
        let encrypted = crypt(key, &nonce.0, &aad, bytes, true)?;
        let mut object = Self {
            header,
            nonce: URL_SAFE_NO_PAD.encode(nonce.0),
            digest: blake3::hash(&encrypted).to_hex().to_string(),
            ciphertext: URL_SAFE_NO_PAD.encode(&encrypted),
            signature: String::new(),
        };
        object.signature = device.sign(&object.signed()?)?;
        Ok(object)
    }

    pub fn decrypt(&self, membership: &Membership, key: &CollectionKey) -> io::Result<Vec<u8>> {
        let encrypted = self.verify_ciphertext(membership)?;
        let aad = serde_json::to_vec(&("DevAtlas encrypted object v1", &self.header))?;
        crypt(key, &open_bytes(&self.nonce)?, &aad, &encrypted, false)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Recovery {
    protocol: u32,
    fingerprint: String,
    nonce: String,
    encrypted: String,
}

impl Recovery {
    pub fn export(device: &Device) -> io::Result<(Self, Secret<32>)> {
        let fingerprint = device.public.fingerprint()?;
        let key = Secret::<32>::random()?;
        let nonce = Secret::<24>::random()?;
        let aad = serde_json::to_vec(&("DevAtlas encrypted device recovery v1", &fingerprint))?;
        let mut bytes = serde_json::to_vec(&device.record())?;
        let sealed = crypt(&key, &nonce.0, &aad, &bytes, true);
        unsafe { (sodium()?.wipe)(bytes.as_mut_ptr(), bytes.len()) };
        Ok((
            Self {
                protocol: 1,
                fingerprint,
                nonce: URL_SAFE_NO_PAD.encode(nonce.0),
                encrypted: URL_SAFE_NO_PAD.encode(sealed?),
            },
            key,
        ))
    }

    pub fn open(&self, key: &str) -> io::Result<Device> {
        if self.protocol != 1 || self.encrypted.len() > 4096 || self.fingerprint.len() != 64 {
            return Err(store::error("invalid encrypted device recovery bundle"));
        }
        let key = Secret(open_bytes(key)?);
        let bytes = URL_SAFE_NO_PAD
            .decode(&self.encrypted)
            .map_err(|_| store::error("invalid recovery encoding"))?;
        let aad =
            serde_json::to_vec(&("DevAtlas encrypted device recovery v1", &self.fingerprint))?;
        let mut opened = crypt(&key, &open_bytes(&self.nonce)?, &aad, &bytes, false)?;
        let device = serde_json::from_slice::<DeviceRecord>(&opened)
            .map_err(io::Error::from)
            .and_then(|record| Device::from_record(&record));
        unsafe { (sodium()?.wipe)(opened.as_mut_ptr(), opened.len()) };
        let device = device?;
        if device.public.fingerprint()? != self.fingerprint {
            return Err(store::error("recovered device fingerprint mismatch"));
        }
        Ok(device)
    }
}

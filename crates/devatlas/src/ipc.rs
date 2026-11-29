use crate::linux;
use std::{
    env, fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::Duration,
};

pub const MAJOR: u64 = 1;
pub const MINOR: u64 = 1;
pub const MAX_FRAME: usize = 1024 * 1024;
pub const STATUS: u64 = 1;
pub const ADD_ROOT: u64 = 2;
pub const REMOVE_ROOT: u64 = 3;
pub const LIST_ROOTS: u64 = 4;
pub const SCAN: u64 = 5;
pub const SEARCH: u64 = 6;
pub const HIT: u64 = 7;
pub const RESOLVE: u64 = 8;
pub const CANCEL: u64 = 9;
pub const INSPECT: u64 = 10;
pub const PREVIEW: u64 = 11;
pub const ENRICHMENT: u64 = 12;
pub const ROOT_SHELL: u64 = 13;
pub const ROOT_GIT: u64 = 14;
pub const GIT_HISTORY: u64 = 15;
pub const LSP_IMPORT: u64 = 16;
pub const MEDIA_RANGE: u64 = 17;
pub const REMOTE_HELLO: u64 = 18;

pub const LEXICAL: u64 = 0;
pub const LITERAL: u64 = 1;
pub const REGEX: u64 = 2;
pub const SEMANTIC: u64 = 3;
pub const HYBRID: u64 = 4;
pub const IMAGE_EXAMPLE: u64 = 5;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid protocol frame")
}

enum Wire<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Unknown,
}

fn varint(mut n: u64, output: &mut Vec<u8>) {
    while n >= 128 {
        output.push((n as u8 & 127) | 128);
        n >>= 7;
    }
    output.push(n as u8);
}

fn read_varint(input: &mut &[u8]) -> io::Result<u64> {
    let mut result = 0;
    for shift in (0..=63).step_by(7) {
        let (&byte, rest) = input.split_first().ok_or_else(invalid)?;
        *input = rest;
        if shift == 63 && byte > 1 {
            return Err(invalid());
        }
        result |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(result);
        }
    }
    Err(invalid())
}

fn take<'a>(input: &mut &'a [u8], size: usize) -> io::Result<&'a [u8]> {
    if size > input.len() {
        return Err(invalid());
    }
    let (output, rest) = input.split_at(size);
    *input = rest;
    Ok(output)
}

fn field<'a>(input: &mut &'a [u8]) -> io::Result<(u64, Wire<'a>)> {
    let key = read_varint(input)?;
    let number = key >> 3;
    if number == 0 || number >= 1 << 29 {
        return Err(invalid());
    }
    let value = match key & 7 {
        0 => Wire::Number(read_varint(input)?),
        2 => {
            let n = usize::try_from(read_varint(input)?).map_err(|_| invalid())?;
            Wire::Bytes(take(input, n)?)
        }
        1 => {
            take(input, 8)?;
            Wire::Unknown
        }
        5 => {
            take(input, 4)?;
            Wire::Unknown
        }
        _ => return Err(invalid()),
    };
    Ok((number, value))
}

pub trait Message: Default {
    fn encode(&self) -> Vec<u8>;
    fn decode(input: &[u8]) -> io::Result<Self>;
}

macro_rules! type_of {
    (int) => { u64 };
    (flag) => { bool };
    (text) => { String };
    (bytes) => { Vec<u8> };
    ($kind:ident) => { Vec<$kind> };
}
macro_rules! decode {
    (int, $dst:expr, $value:expr) => {
        if let Wire::Number(n) = $value {
            $dst = n;
        }
    };
    (flag, $dst:expr, $value:expr) => {
        if let Wire::Number(n) = $value {
            $dst = n != 0;
        }
    };
    (text, $dst:expr, $value:expr) => {
        if let Wire::Bytes(b) = $value {
            $dst = std::str::from_utf8(b).map_err(|_| invalid())?.to_owned();
        }
    };
    (bytes, $dst:expr, $value:expr) => {
        if let Wire::Bytes(b) = $value {
            $dst = b.to_vec();
        }
    };
    ($kind:ident, $dst:expr, $value:expr) => {
        if let Wire::Bytes(b) = $value {
            if $dst.len() >= 128 {
                return Err(invalid());
            }
            $dst.push($kind::decode(b)?);
        }
    };
}
fn number(output: &mut Vec<u8>, key: u64, n: u64) {
    if n == 0 {
        return;
    }
    varint(key << 3, output);
    varint(n, output);
}
fn bytes(output: &mut Vec<u8>, key: u64, body: &[u8]) {
    if body.is_empty() {
        return;
    }
    varint((key << 3) | 2, output);
    varint(body.len() as u64, output);
    output.extend_from_slice(body);
}
macro_rules! encode {
    (int, $dst:expr, $key:expr, $value:expr) => {
        number($dst, $key, *$value)
    };
    (flag, $dst:expr, $key:expr, $value:expr) => {
        number($dst, $key, u64::from(*$value))
    };
    (text, $dst:expr, $key:expr, $value:expr) => {
        bytes($dst, $key, $value.as_bytes())
    };
    (bytes, $dst:expr, $key:expr, $value:expr) => {
        bytes($dst, $key, $value)
    };
    ($kind:ident, $dst:expr, $key:expr, $value:expr) => {
        for value in $value {
            bytes($dst, $key, &value.encode());
        }
    };
}
macro_rules! message {
    ($name:ident, $($id:literal => $key:ident : $kind:ident),+ $(,)?) => {
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct $name { $(pub $key: type_of!($kind)),+ }
        impl Message for $name {
            fn encode(&self) -> Vec<u8> {
                let mut output = Vec::new();
                $(encode!($kind, &mut output, $id, &self.$key);)+
                output
            }
            fn decode(mut input: &[u8]) -> io::Result<Self> {
                let mut result = Self::default();
                while !input.is_empty() {
                    let (key, value) = field(&mut input)?;
                    match key {
                        $($id => { decode!($kind, result.$key, value); },)+
                        _ => {}
                    }
                }
                Ok(result)
            }
        }
    };
}

message!(Request,
    1 => major: int, 2 => minor: int, 3 => id: int, 4 => op: int, 5 => workspace: text,
    6 => query: text, 7 => path: bytes, 8 => root: text, 9 => hit: text, 10 => limit: int,
    11 => cursor: text, 12 => mode: int, 13 => fold: flag, 14 => poll: flag, 15 => deadline_ms: int, 16 => notebook_outputs: flag, 17 => shell_only: flag, 18 => payload: bytes, 19 => start_ms: int, 20 => end_ms: int,
);
message!(Hit,
    1 => id: text, 2 => root: text, 3 => workspace: text, 4 => path: bytes, 5 => kind: text,
    6 => revision: int, 7 => line: int, 8 => offset: int, 9 => snippet: text, 10 => match_start: int,
    11 => match_end: int, 12 => state: text,
    13 => locations: Location, 14 => evidence: text,
);
message!(Location,
    1 => kind: text, 2 => page: int, 3 => cell: text, 4 => index: int,
    5 => line: int, 6 => column: int, 7 => start_ms: int, 8 => end_ms: int,
    9 => x: int, 10 => y: int, 11 => width: int, 12 => height: int,
    13 => confidence: int, 14 => symbol: text, 15 => oid: text,
    16 => end_line: int, 17 => end_column: int,
    18 => dependency_state: text, 19 => dependency_path: bytes, 20 => speech_coverage: text,
);
message!(RootInfo,
    1 => id: text, 2 => workspace: text, 3 => path: bytes, 4 => coverage: text,
    5 => job: text, 6 => watched: int, 7 => last_reconciled: int, 8 => poll: flag, 9 => notebook_outputs: flag, 10 => shell_search: flag,
);
message!(Response,
    1 => major: int, 2 => minor: int, 3 => id: int, 4 => error: text, 5 => message: text,
    6 => hits: Hit, 7 => roots: RootInfo, 8 => cursor: text, 9 => partial: flag,
    10 => files: int, 11 => content_files: int, 12 => bytes: int, 13 => limit: int,
    14 => generation: int, 15 => checkpoint: int, 16 => pending: int, 17 => free: int, 18 => watch_overflows: int, 19 => extraction_pending: int, 20 => rebuilding: flag, 21 => write_paused: flag,
    22 => enrichment_pending: int, 23 => enrichment_partial: int, 24 => sandbox_abi: int, 25 => preview: bytes,
    26 => enrichment_pause: text, 27 => vector_count: int, 28 => vector_failed: int, 29 => model_status: text,
    30 => capabilities: int,
);

impl Request {
    pub fn validate(&self) -> io::Result<()> {
        if self.major != MAJOR
            || self.id == 0
            || self.path.len() > 4096
            || self.workspace.len() > 80
            || self.query.len() > 2048
            || self.cursor.len() > 128
            || self.root.len() > 64
            || self.hit.len() > 128
            || self.limit > 100
            || self.mode > IMAGE_EXAMPLE
            || self.payload.len() > crate::lsp::LIMIT
            || self.deadline_ms > 30_000
        {
            return Err(invalid());
        }
        Ok(())
    }
}

pub fn read_message<T: Message>(stream: &mut impl Read) -> io::Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > MAX_FRAME {
        return Err(invalid());
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes)?;
    T::decode(&bytes)
}

pub fn write_message(stream: &mut impl Write, message: &impl Message) -> io::Result<()> {
    let encoded = message.encode();
    if encoded.is_empty() || encoded.len() > MAX_FRAME {
        return Err(invalid());
    }
    stream.write_all(&(encoded.len() as u32).to_be_bytes())?;
    stream.write_all(&encoded)
}

#[derive(Clone)]
pub struct Locations {
    pub data: PathBuf,
    pub cache: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
    pub runtime: PathBuf,
}

impl Locations {
    pub fn from_env() -> io::Result<Self> {
        fn absolute(name: &str) -> Option<PathBuf> {
            env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        }
        let home = absolute("HOME");
        let locate = |xdg: &str, suffix: &str| -> io::Result<PathBuf> {
            absolute(xdg)
                .or_else(|| home.as_ref().map(|p| p.join(suffix)))
                .map(|p| p.join("devatlas"))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "set HOME or the corresponding XDG directory",
                    )
                })
        };
        let runtime = absolute("XDG_RUNTIME_DIR").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "set XDG_RUNTIME_DIR to a private user-owned directory",
            )
        })?;
        Ok(Self {
            data: locate("XDG_DATA_HOME", ".local/share")?,
            cache: locate("XDG_CACHE_HOME", ".cache")?,
            state: locate("XDG_STATE_HOME", ".local/state")?,
            config: locate("XDG_CONFIG_HOME", ".config")?,
            runtime: runtime.join("devatlas"),
        })
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime.join("atlas.sock")
    }

    pub fn delete_local_data(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        self.prepare()?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(0o400000)
            .open(self.state.join("daemon.lock"))?;
        if unsafe { linux::flock(lock.as_raw_fd(), 2 | 4) } != 0 {
            return Err(io::Error::other(
                "stop the DevAtlas daemon before deleting local data",
            ));
        }
        for folder in [&self.config, &self.data, &self.cache, &self.state] {
            for file in fs::read_dir(folder)? {
                let file = file?;
                if folder == &self.state && file.file_name() == "daemon.lock" {
                    continue;
                }
                if file.file_type()?.is_dir() {
                    fs::remove_dir_all(file.path())?;
                } else {
                    fs::remove_file(file.path())?;
                }
            }
        }
        Ok(())
    }

    pub fn dirs(&self) -> [&Path; 5] {
        [
            &self.data,
            &self.cache,
            &self.state,
            &self.config,
            &self.runtime,
        ]
    }

    pub fn prepare(&self) -> io::Result<()> {
        let parent = self.runtime.parent().ok_or_else(invalid)?;
        let meta = fs::symlink_metadata(parent)?;
        if !meta.is_dir() || meta.uid() != linux::uid() || meta.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe runtime parent",
            ));
        }
        for dir in self.dirs() {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)?;
            let meta = fs::symlink_metadata(dir)?;
            if !meta.is_dir() || meta.uid() != linux::uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe application directory",
                ));
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        if fs::canonicalize(&self.data)? == fs::canonicalize(&self.cache)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "data and cache must be distinct",
            ));
        }
        Ok(())
    }
}

pub fn call(socket: &Path, request: &Request) -> io::Result<Response> {
    #[cfg(feature = "pipe-tests")]
    if let Ok(spec) = env::var("DEVATLAS_TEST_CLIENT_FDS") {
        let (read, write) = spec.split_once(',').ok_or_else(invalid)?;
        let mut read = inherited(read)?;
        let mut write = inherited(write)?;
        return exchange(&mut read, &mut write, request);
    }
    call_socket(socket, request, Duration::from_secs(35))
}

pub(crate) fn call_socket(
    socket: &Path,
    request: &Request,
    timeout: Duration,
) -> io::Result<Response> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout.min(Duration::from_secs(3))))?;
    exchange(&mut &stream, &mut &stream, request)
}

fn exchange(
    read: &mut impl Read,
    write: &mut impl Write,
    request: &Request,
) -> io::Result<Response> {
    write_message(write, request)?;
    let response: Response = read_message(read)?;
    if response.major != MAJOR || response.id != request.id {
        return Err(invalid());
    }
    Ok(response)
}

#[cfg(feature = "pipe-tests")]
pub(crate) fn inherited(value: &str) -> io::Result<fs::File> {
    use std::os::fd::{BorrowedFd, OwnedFd};
    let fd = value
        .parse::<i32>()
        .ok()
        .filter(|n| *n >= 3)
        .ok_or_else(invalid)?;
    extern "C" {
        fn fcntl(fd: i32, command: i32, ...) -> i32;
    }
    // Accept an open descriptor inherited exclusively by the test harness.
    if unsafe { fcntl(fd, 1) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd: OwnedFd = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
    Ok(fs::File::from(fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_round_trip_preserves_path_bytes() {
        let request = Request {
            major: MAJOR,
            id: 27,
            op: ADD_ROOT,
            path: b"/tmp/non-utf8-\xff".to_vec(),
            workspace: "fixture".into(),
            poll: true,
            ..Request::default()
        };
        let mut frame = Vec::new();
        write_message(&mut frame, &request).unwrap();
        assert_eq!(
            read_message::<Request>(&mut frame.as_slice()).unwrap(),
            request
        );
    }

    #[test]
    fn frame_and_varints_reject_unbounded_input() {
        let frame = ((MAX_FRAME + 1) as u32).to_be_bytes();
        assert!(read_message::<Request>(&mut frame.as_slice()).is_err());
        assert!(Request::decode(&[8, 255, 255, 255, 255, 255, 255, 255, 255, 255, 2]).is_err());
        assert!(Request::decode(&[0]).is_err());
        assert!(Request::decode(&[0x32, 20, b'x']).is_err());
    }
}

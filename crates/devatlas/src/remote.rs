use crate::{
    catalog::{self, Root},
    ipc::{self, Locations, Request, Response},
    linux, policy, search,
    sqlite::Db,
};
use std::{
    fs,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path},
    time::{Duration, Instant},
};

mod client;
pub use client::{command, federated, hit_host, resolve, Coverage};

const MAX_RESULTS: u64 = 20;
const MAX_DEADLINE_MS: u64 = 2500;
const MAX_EXCERPT_BYTES: usize = 512;
const CAPABILITIES: u64 = 1 | 2 | 4;

fn root_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn enrolled_root(locations: &Locations, id: &str) -> io::Result<Root> {
    let db = Db::open(&locations.data.join("catalog.sqlite"), false)?;
    let root = catalog::roots(&db)?
        .into_iter()
        .find(|root| root.id == id && root.coverage != "revoked")
        .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "root is not enrolled"))?;
    root.open()?;
    Ok(root)
}

pub fn set_share(locations: &Locations, id: &str, enabled: bool) -> io::Result<()> {
    if !root_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid root ID",
        ));
    }
    locations.prepare()?;
    let grant = locations.config.join(format!("remote-share-{id}"));
    if !enabled {
        return match fs::remove_file(grant) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    }
    enrolled_root(locations, id)?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&grant)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => check_share(&grant),
        Err(error) => Err(error),
    }
}

fn check_share(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.uid() != linux::uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid share grant",
        ));
    }
    Ok(())
}

fn shared_root(locations: &Locations, id: &str) -> io::Result<Root> {
    if !root_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid root ID",
        ));
    }
    check_share(&locations.config.join(format!("remote-share-{id}")))?;
    enrolled_root(locations, id)
}

fn response(request: &Request, error: &str, message: &str) -> Response {
    Response {
        major: ipc::MAJOR,
        minor: ipc::MINOR,
        id: request.id,
        error: error.into(),
        message: message.into(),
        ..Response::default()
    }
}

fn execute(locations: &Locations, request: &Request, forced_root: Option<&str>) -> Response {
    let invalid = || {
        response(
            request,
            "invalid_request",
            "request exceeds protocol limits",
        )
    };
    let denied = || {
        response(
            request,
            "permission_denied",
            "root is outside the active remote scope",
        )
    };
    if request.major != ipc::MAJOR || request.minor > ipc::MINOR {
        return response(
            request,
            "unsupported",
            "unsupported remote protocol version",
        );
    }
    if request.validate().is_err() || !request.path.is_empty() || !request.payload.is_empty() {
        return invalid();
    }
    if forced_root.is_some_and(|scope| request.root != scope) {
        return denied();
    }
    let op = match request.op {
        ipc::STATUS => ipc::LIST_ROOTS,
        ipc::SEARCH if request.mode <= ipc::REGEX => ipc::SEARCH,
        ipc::HIT | ipc::RESOLVE if !request.hit.starts_with(['g', 'v']) => request.op,
        _ => {
            return response(
                request,
                "unsupported",
                "operation is outside remote capabilities",
            )
        }
    };
    let Ok(root) = shared_root(locations, &request.root) else {
        return denied();
    };
    if !request.workspace.is_empty() && root.workspace != request.workspace {
        return denied();
    }
    let Ok(random) = catalog::random_id() else {
        return response(request, "unavailable", "could not allocate a request ID");
    };
    let id = u64::from_str_radix(&random[..16], 16)
        .expect("hex random ID")
        .max(1);
    let scoped = Request {
        major: ipc::MAJOR,
        minor: ipc::MINOR,
        id,
        op,
        root: root.id.clone(),
        workspace: root.workspace.clone(),
        query: request.query.clone(),
        hit: request.hit.clone(),
        mode: request.mode,
        fold: request.fold,
        cursor: request.cursor.clone(),
        limit: if request.limit == 0 {
            MAX_RESULTS
        } else {
            request.limit.min(MAX_RESULTS)
        },
        deadline_ms: if request.deadline_ms == 0 {
            MAX_DEADLINE_MS
        } else {
            request.deadline_ms.min(MAX_DEADLINE_MS)
        },
        ..Request::default()
    };
    if op == ipc::SEARCH {
        if let Err(search::Failure(code, message)) = search::validate_remote_query(&scoped) {
            return response(request, code, message);
        }
    }
    let Ok(mut result) = ipc::call_socket(&locations.socket(), &scoped, Duration::from_secs(4))
    else {
        return response(request, "unavailable", "remote index is unavailable");
    };
    let Ok(current) = shared_root(locations, &request.root) else {
        return denied();
    };
    if current.path != root.path || current.workspace != root.workspace {
        return denied();
    }
    if !result.error.is_empty() {
        return response(
            request,
            &result.error,
            "the remote index could not fulfill the request",
        );
    }
    if op == ipc::LIST_ROOTS {
        let Some(status) = result.roots.into_iter().find(|item| item.id == root.id) else {
            return denied();
        };
        let mut reply = response(request, "", "");
        reply.roots.push(status);
        return reply;
    }
    let Ok(dir) = current.open() else {
        return denied();
    };
    let count = result.hits.len();
    result.hits.retain_mut(|hit| {
        if hit.root != root.id || hit.workspace != root.workspace || hit.kind == "git" {
            return false;
        }
        let Ok(path) = linux::path(&hit.path).strip_prefix(&current.path) else {
            return false;
        };
        if !safe_relative(path)
            || !matches!(policy::path_allowed(&dir, path), Ok(true))
            || linux::open_beneath(&dir, path, false).is_err()
        {
            return false;
        }
        hit.path = path.as_os_str().as_bytes().to_vec();
        let size = hit
            .snippet
            .floor_char_boundary(MAX_EXCERPT_BYTES.min(hit.snippet.len()));
        hit.snippet.truncate(size);
        hit.match_start = hit.match_start.min(size as u64);
        hit.match_end = hit.match_end.min(size as u64);
        hit.locations.truncate(8);
        for loc in &mut hit.locations {
            loc.dependency_path.clear();
        }
        true
    });
    if matches!(op, ipc::HIT | ipc::RESOLVE) && result.hits.len() != 1 {
        return response(
            request,
            "stale_revision",
            "remote hit is no longer available",
        );
    }
    let mut reply = response(request, "", "");
    reply.partial = result.partial || result.hits.len() != count;
    reply.hits = result.hits;
    reply.cursor = result.cursor;
    reply
}

fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.as_os_str().len() <= 4096
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

struct TimedIo<T> {
    inner: T,
    until: Instant,
}

impl<T: AsRawFd> TimedIo<T> {
    fn new(inner: T, until: Instant) -> io::Result<Self> {
        let fd = inner.as_raw_fd();
        // This process owns the channel and uses no buffered handles to it.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { inner, until })
    }

    fn wait_for(&self, events: libc::c_short) -> io::Result<()> {
        let mut fd = libc::pollfd {
            fd: self.inner.as_raw_fd(),
            events,
            revents: 0,
        };
        loop {
            let left = self.until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let timeout = left.as_millis().clamp(1, i32::MAX as u128) as i32;
            match unsafe { libc::poll(&mut fd, 1, timeout) } {
                n if n > 0 => return Ok(()),
                0 => continue,
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }
}

impl<T: Read + AsRawFd> Read for TimedIo<T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            self.wait_for(libc::POLLIN)?;
            match self.inner.read(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                result => return result,
            }
        }
    }
}

impl<T: Write + AsRawFd> Write for TimedIo<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            self.wait_for(libc::POLLOUT)?;
            match self.inner.write(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub fn serve_stdio(locations: &Locations, forced_root: Option<&str>) -> io::Result<()> {
    if forced_root.is_some_and(|scope| !root_id(scope)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid forced-command root",
        ));
    }
    let until = Instant::now() + Duration::from_secs(10);
    let input = fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = fs::File::from(io::stdout().as_fd().try_clone_to_owned()?);
    serve(
        locations,
        &mut TimedIo::new(input, until)?,
        &mut TimedIo::new(output, until)?,
        forced_root,
    )
}

fn serve(
    locations: &Locations,
    input: &mut impl Read,
    output: &mut impl Write,
    forced_root: Option<&str>,
) -> io::Result<()> {
    let hello: Request = ipc::read_message(input)?;
    let expected = Request {
        major: hello.major,
        minor: hello.minor,
        id: hello.id,
        op: ipc::REMOTE_HELLO,
        ..Request::default()
    };
    let mut reply = if hello != expected || hello.validate().is_err() || hello.minor > ipc::MINOR {
        response(&hello, "unsupported", "remote protocol handshake required")
    } else {
        let mut reply = response(&hello, "", "");
        reply.capabilities = CAPABILITIES;
        reply.limit = MAX_RESULTS;
        reply
    };
    // Handshake success is required before any request can reach the daemon.
    ipc::write_message(output, &reply)?;
    output.flush()?;
    if reply.error.is_empty() {
        let request = ipc::read_message(input)?;
        reply = execute(locations, &request, forced_root);
        ipc::write_message(output, &reply)?;
        output.flush()?;
    }
    Ok(())
}

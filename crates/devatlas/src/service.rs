use crate::{
    catalog::{self, Root, ScanEntry, Storage, INDEX_BYTES},
    ipc::{self, Locations, Request, Response},
    linux::{self, Stamp},
    policy::{self, Rules},
    projection::Projector,
    search::{self, Failure},
    sqlite::{
        self, Db,
        Value::{Int, Text},
    },
};
use std::{
    collections::{BTreeSet, HashMap},
    env,
    ffi::{c_char, CString, OsStr},
    fs::{self, File, OpenOptions, ReadDir},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const BATCH: i64 = 512;
const PROJECT_BATCH: i64 = 4096;
const CONTROL_LIMIT: usize = 32;
const PEERS: usize = 12;
const WRITE_RESERVE: u64 = 12_000_000;

type Cancel = Arc<AtomicBool>;
type Requests = Arc<Mutex<HashMap<u64, Cancel>>>;
type Reply = SyncSender<search::Result<Response>>;

#[derive(Clone)]
pub(crate) struct RequestBudget {
    deadline: Instant,
    token: Cancel,
    peer: Option<i32>,
}

impl RequestBudget {
    pub fn expired(&self) -> bool {
        self.token.load(Ordering::Relaxed)
            || Instant::now() >= self.deadline
            || self.peer.is_some_and(linux::disconnected)
    }
}

struct Control {
    request: Request,
    cancelled: Cancel,
    reply: Reply,
}

fn config_number(key: &str, default: u64, min: u64, max: u64) -> io::Result<u64> {
    match env::var(key) {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|n| (*n >= min) && (*n <= max))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {key}"))),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {key}"),
        )),
    }
}

pub fn serve(locations: Locations) -> io::Result<()> {
    locations.prepare()?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(0o400000)
        .open(locations.state.join("daemon.lock"))?;
    // LOCK_EX | LOCK_NB. The open descriptor owns the lock until process exit.
    if unsafe { linux::flock(lock.as_raw_fd(), 2 | 4) } != 0 {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another daemon holds the state lock",
        ));
    }
    let storage = Storage {
        dir: locations.data.clone(),
        cache: locations.cache.clone(),
        limit: config_number("DEVATLAS_INDEX_BYTES", INDEX_BYTES, 16_000_000, INDEX_BYTES)?,
        snapshot: Default::default(),
        write_paused: Default::default(),
        enrichment_pause: Default::default(),
    };
    let poll = config_number("DEVATLAS_POLL_SECONDS", 300, 1, 3600)?;
    let max_watches = config_number("DEVATLAS_MAX_WATCHES", 65_536, 0, 65_536)? as usize;
    let (send, receive) = mpsc::sync_channel(CONTROL_LIMIT);
    let (ready, startup) = mpsc::sync_channel(1);
    let protected_dirs = locations
        .dirs()
        .into_iter()
        .map(fs::canonicalize)
        .collect::<io::Result<Vec<_>>>()?;
    let writer_storage = storage.clone();
    thread::Builder::new()
        .name("atlas-writer".into())
        .spawn(move || {
            let initialized = Engine::new(writer_storage, protected_dirs, poll, max_watches);
            match initialized {
                Ok(engine) => {
                    if ready.send(Ok(())).is_ok() {
                        engine.run(&receive);
                    }
                }
                Err(err) => {
                    let _ = ready.send(Err(err));
                }
            }
        })?;
    startup
        .recv()
        .map_err(io::Error::other)?
        .map_err(io::Error::other)?;
    #[cfg(feature = "pipe-tests")]
    if env::var_os("DEVATLAS_TEST_STDIO").is_some() {
        let requests = Arc::new(Mutex::new(HashMap::new()));
        let mut read = io::stdin().lock();
        let mut write = io::stdout().lock();
        while handle_frame(&mut read, &mut write, &storage, &send, &requests).is_ok() {
            io::Write::flush(&mut write)?;
        }
        return Ok(());
    }
    let socket = locations.socket();
    if let Ok(meta) = fs::symlink_metadata(&socket) {
        if !meta.file_type().is_socket() || meta.uid() != linux::uid() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "unsafe socket path",
            ));
        }
        match UnixStream::connect(&socket) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "socket already active",
                ))
            }
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(&socket)?,
            Err(err) => return Err(err),
        }
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(PEERS)
        .build()?
        .block_on(accept(listener, storage, send))
}

async fn accept(
    listener: UnixListener,
    storage: Storage,
    controls: SyncSender<Control>,
) -> io::Result<()> {
    let listener = tokio::net::UnixListener::from_std(listener)?;
    let slots = Arc::new(tokio::sync::Semaphore::new(PEERS));
    let requests = Arc::new(Mutex::new(HashMap::new()));
    loop {
        let (peer, _) = listener.accept().await?;
        if !linux::same_user(peer.as_raw_fd()) {
            continue;
        }
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let storage = storage.clone();
        let controls = controls.clone();
        let requests = requests.clone();
        tokio::spawn(async move {
            let _ = handle_peer(peer, storage, controls, requests, permit).await;
        });
    }
}

async fn handle_peer(
    mut peer: tokio::net::UnixStream,
    storage: Storage,
    controls: SyncSender<Control>,
    requests: Requests,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> io::Result<()> {
    use crate::ipc::Message;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::timeout,
    };
    let limits = Duration::from_secs(2);
    let request: Request = timeout(limits, async {
        let length = peer.read_u32().await? as usize;
        if length == 0 || length > ipc::MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid protocol frame",
            ));
        }
        let mut data = vec![0; length];
        peer.read_exact(&mut data).await?;
        Request::decode(&data)
    })
    .await
    .map_err(io::Error::other)??;

    // Keep the socket and slot alive through the blocking catalog and policy checks.
    let fd = peer.as_raw_fd();
    let (response, _permit) = tokio::task::spawn_blocking(move || {
        let response = make_response(&request, &storage, &controls, &requests, Some(fd));
        (response, permit)
    })
    .await
    .map_err(io::Error::other)?;
    let frame = response.encode();
    if frame.len() > ipc::MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    timeout(limits, async {
        peer.write_u32(frame.len() as u32).await?;
        peer.write_all(&frame).await
    })
    .await
    .map_err(io::Error::other)??;
    Ok(())
}

#[cfg(feature = "pipe-tests")]
fn handle_frame(
    read: &mut impl Read,
    write: &mut impl io::Write,
    storage: &Storage,
    controls: &SyncSender<Control>,
    requests: &Requests,
) -> io::Result<()> {
    let request: Request = ipc::read_message(read)?;
    ipc::write_message(
        write,
        &make_response(&request, storage, controls, requests, None),
    )
}

fn make_response(
    request: &Request,
    storage: &Storage,
    controls: &SyncSender<Control>,
    requests: &Requests,
    peer: Option<i32>,
) -> Response {
    let outcome = if request.major != ipc::MAJOR {
        Err(Failure("unsupported", "unsupported protocol major version"))
    } else if request.validate().is_err() {
        Err(Failure(
            "invalid_request",
            "request fields exceed protocol limits",
        ))
    } else {
        dispatch(peer, request, storage, controls, requests)
    };
    let mut response = outcome.unwrap_or_else(|Failure(error, message)| Response {
        error: error.into(),
        message: message.into(),
        ..Response::default()
    });
    response.major = ipc::MAJOR;
    response.minor = ipc::MINOR;
    response.id = request.id;
    response
}

fn dispatch(
    peer: Option<i32>,
    request: &Request,
    storage: &Storage,
    controls: &SyncSender<Control>,
    requests: &Requests,
) -> search::Result<Response> {
    if request.op == ipc::CANCEL {
        let id = request
            .hit
            .parse::<u64>()
            .map_err(|_| Failure("invalid_request", "invalid cancel ID"))?;
        if let Some(token) = requests.lock().unwrap().get(&id) {
            token.store(true, Ordering::Relaxed);
        }
        return Ok(Response::default());
    }
    let token = Arc::new(AtomicBool::new(false));
    {
        let mut tracked = requests.lock().unwrap();
        if tracked.contains_key(&request.id) {
            return Err(Failure("busy", "request ID already in flight"));
        }
        tracked.insert(request.id, token.clone());
    }
    let deadline = Instant::now()
        + Duration::from_millis(if request.deadline_ms == 0 {
            3000
        } else {
            request.deadline_ms
        });
    let budget = RequestBudget {
        deadline,
        token: token.clone(),
        peer,
    };
    let result = match request.op {
        ipc::SEARCH => search::run(storage, request, &budget),
        ipc::STATUS | ipc::LIST_ROOTS => search::status(storage, request),
        ipc::HIT | ipc::RESOLVE => search::get_hit(storage, request),
        ipc::INSPECT => search::inspect(storage, request),
        ipc::PREVIEW => search::preview(storage, request, &budget),
        ipc::ADD_ROOT
        | ipc::REMOVE_ROOT
        | ipc::SCAN
        | ipc::ENRICHMENT
        | ipc::ROOT_SHELL
        | ipc::ROOT_GIT
        | ipc::GIT_HISTORY
        | ipc::LSP_IMPORT
        | ipc::MEDIA_RANGE => {
            let (reply, received) = mpsc::sync_channel(1);
            match controls.try_send(Control {
                request: request.clone(),
                cancelled: token.clone(),
                reply,
            }) {
                Ok(()) => loop {
                    match received.recv_timeout(Duration::from_millis(40)) {
                        Ok(result) => break result,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            break Err(Failure("unavailable", "writer is offline"))
                        }
                        Err(_) if budget.expired() => {
                            break Err(Failure("deadline_exceeded", "control request interrupted"))
                        }
                        Err(_) => {}
                    }
                },
                Err(_) => Err(Failure("busy", "control queue is full")),
            }
        }
        _ => Err(Failure("unsupported", "unknown operation")),
    };
    token.store(true, Ordering::Relaxed);
    requests.lock().unwrap().remove(&request.id);
    result
}

struct Engine {
    enricher: crate::enrichment::Enricher,
    git: crate::git::Indexer,
    vectors: crate::vectors::Indexer,
    power: crate::power::State,
    paused: bool,
    battery_enabled: bool,
    storage: Storage,
    protected_dirs: Vec<PathBuf>,
    db: Db,
    projector: Option<Projector>,
    last_projection: Instant,
    reconcile_after_failure: bool,
    watches: Watcher,
    poll: u64,
    scanner: Option<Scanner>,
    retry_scans: BTreeSet<String>,
}

impl Engine {
    fn new(
        storage: Storage,
        protected_dirs: Vec<PathBuf>,
        poll: u64,
        max_watches: usize,
    ) -> sqlite::Result<Self> {
        let db = storage.writer()?;
        let projector = Projector::open(&storage)?;
        let paused = db.scalar(
            "SELECT coalesce((SELECT value FROM settings WHERE key='enrichment_paused'),0)",
            &[],
        )? != 0;
        let battery_enabled = db.scalar(
            "SELECT coalesce((SELECT value FROM settings WHERE key='enrichment_on_battery'),0)",
            &[],
        )? != 0;
        db.exec("UPDATE jobs SET state='queued' WHERE state!='cancelled'")?;
        Ok(Self {
            enricher: crate::enrichment::Enricher::new(storage.dir.clone()),
            storage,
            protected_dirs,
            git: Default::default(),
            vectors: Default::default(),
            power: Default::default(),
            paused,
            battery_enabled,
            db,
            projector: Some(projector),
            last_projection: Instant::now(),
            reconcile_after_failure: false,
            watches: Watcher::new(max_watches),
            poll,
            scanner: None,
            retry_scans: BTreeSet::new(),
        })
    }

    fn run(mut self, controls: &Receiver<Control>) {
        let mut last_error = None;
        loop {
            for _ in 0..4 {
                match controls.try_recv() {
                    Ok(command) => {
                        let response = if command.cancelled.load(Ordering::Relaxed) {
                            Err(Failure("deadline_exceeded", "control request interrupted"))
                        } else {
                            self.command(&command.request)
                        };
                        let _ = command.reply.send(response);
                    }
                    Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => break,
                }
            }
            match self.step() {
                Ok(busy) => {
                    last_error = None;
                    if !busy {
                        thread::sleep(Duration::from_millis(35));
                    }
                }
                Err(err) => {
                    self.reconcile_after_failure = true;
                    if err.0 & 255 == 13 {
                        self.storage.write_paused.store(true, Ordering::Relaxed);
                    }
                    if last_error != Some(err.0) {
                        eprintln!("DevAtlas writer retry, SQLite error {}", err.0);
                        last_error = Some(err.0);
                    }
                    if let Some(scan) = self.scanner.take() {
                        let code = if err.0 & 255 == 13 {
                            "quota"
                        } else {
                            "retrying"
                        };
                        let _ = catalog::state(
                            &self.db,
                            &scan.root.id,
                            code,
                            "retryable",
                            scan.watched,
                            true,
                        );
                    }
                    thread::sleep(Duration::from_millis(350));
                }
            }
        }
    }

    fn command(&mut self, request: &Request) -> search::Result<Response> {
        let mut response = Response::default();
        let roots = catalog::roots(&self.db)?;
        match request.op {
            ipc::ENRICHMENT => {
                if matches!(request.query.as_str(), "battery-on" | "battery-auto") {
                    self.battery_enabled = request.query == "battery-on";
                    self.db.run(
                        "INSERT INTO settings VALUES('enrichment_on_battery',?1)
                        ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                        &[Int(self.battery_enabled as i64)],
                    )?;
                    return Ok(response);
                }
                let paused = match request.query.as_str() {
                    "pause" => true,
                    "resume" => false,
                    _ => return Err(Failure("invalid_request", "choose pause or resume")),
                };
                self.db.run(
                    "INSERT INTO settings VALUES('enrichment_paused',?1)
                    ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    &[Int(paused as i64)],
                )?;
                self.paused = paused;
                if paused {
                    self.enricher.cancel();
                    self.vectors.cancel();
                }
            }
            ipc::LSP_IMPORT => crate::lsp::import(&self.storage, &self.db, request)?,
            ipc::MEDIA_RANGE => crate::media_ranges::queue(&self.storage, &self.db, request)?,
            ipc::ROOT_GIT => {
                let root = roots
                    .iter()
                    .find(|r| r.id == request.root && r.coverage != "revoked")
                    .ok_or(Failure("permission_denied", "root is not approved"))?;
                crate::git::set_grant(&self.db, root, linux::path(&request.path))?;
            }
            ipc::GIT_HISTORY => {
                let root = roots
                    .iter()
                    .find(|r| r.id == request.root && r.coverage != "revoked")
                    .ok_or(Failure("permission_denied", "root is not approved"))?;
                let limit = request
                    .query
                    .parse::<usize>()
                    .map_err(|_| Failure("invalid_request", "invalid Git history limit"))?;
                crate::git::set_history_limit(&self.db, root, limit)?;
            }
            ipc::ROOT_SHELL => {
                let enable = match request.query.as_str() {
                    "on" => 1,
                    "off" => 0,
                    _ => return Err(Failure("invalid_request", "choose on or off")),
                };
                if !roots
                    .iter()
                    .any(|root| root.id == request.root && root.coverage != "revoked")
                {
                    return Err(Failure("permission_denied", "root is not approved"));
                }
                self.db.transaction(|| {
                    self.db.run(
                        "UPDATE roots SET shell_search=?2 WHERE id=?1",
                        &[Text(&request.root), Int(enable)],
                    )?;
                    self.db
                        .exec("UPDATE settings SET value=value+1 WHERE key='policy_generation'")
                })?;
            }
            ipc::ADD_ROOT => {
                if request.workspace.is_empty() || request.workspace.chars().any(char::is_control) {
                    return Err(Failure(
                        "invalid_request",
                        "provide a visible workspace name",
                    ));
                }
                if roots.len() >= 64 || !self.storage.room(1_000_000) {
                    return Err(Failure(
                        "quota_exceeded",
                        "root count or storage limit reached",
                    ));
                }
                let path = linux::path(&request.path);
                if !path.is_absolute() || path == Path::new("/") {
                    return Err(Failure(
                        "permission_denied",
                        "provide a specific absolute root",
                    ));
                }
                // Open the specified path before canonicalization to reject symlink aliases.
                let fd = linux::open_root(path).map_err(|_| {
                    Failure("permission_denied", "root is unreadable or uses a symlink")
                })?;
                let path = fs::canonicalize(path)
                    .map_err(|_| Failure("permission_denied", "root cannot be resolved"))?;
                let meta = fd
                    .metadata()
                    .map_err(|_| Failure("permission_denied", "root is unreadable"))?;
                if path
                    .ancestors()
                    .any(|p| p.file_name().is_some_and(policy::protected))
                    || roots.iter().any(|r| {
                        path.starts_with(&r.path)
                            || r.path.starts_with(&path)
                            || (r.dev == meta.dev() as i64 && r.ino == meta.ino() as i64)
                    })
                    || self
                        .protected_dirs
                        .iter()
                        .any(|p| path.starts_with(p) || p.starts_with(&path))
                {
                    return Err(Failure(
                        "permission_denied",
                        "root overlaps an existing or protected scope",
                    ));
                }
                let root = Root {
                    id: catalog::random_id()
                        .map_err(|_| Failure("unavailable", "root ID unavailable"))?,
                    workspace: request.workspace.clone(),
                    path,
                    dev: meta.dev() as i64,
                    ino: meta.ino() as i64,
                    birth: linux::birth(&fd),
                    poll: request.poll,
                    notebook_outputs: request.notebook_outputs,
                    shell_search: false,
                    git_metadata: None,
                    git_history_limit: 1000,
                    generation: 0,
                    last_scan: 0,
                    coverage: "pending".into(),
                    watched: 0,
                    job: "queued".into(),
                };
                root.open()
                    .map_err(|_| Failure("permission_denied", "root identity changed"))?;
                catalog::add_root(&self.db, &root)?;
                response.roots.push(search::root_info(root));
            }
            ipc::REMOVE_ROOT => {
                let root = roots
                    .iter()
                    .find(|r| {
                        r.id == request.root
                            && r.coverage != "revoked"
                            && (request.workspace.is_empty() || request.workspace == r.workspace)
                    })
                    .ok_or(Failure("not_found", "root does not exist in this scope"))?;
                catalog::revoke(&self.db, &root.id)?;
                self.watches.remove_root(&root.id);
                self.retry_scans.remove(&root.id);
                if self.scanner.as_ref().is_some_and(|s| s.root.id == root.id) {
                    self.scanner = None;
                }
            }
            ipc::SCAN => {
                for root in roots.into_iter().filter(|r| {
                    r.coverage != "revoked"
                        && (request.root.is_empty() || r.id == request.root)
                        && (request.workspace.is_empty() || r.workspace == request.workspace)
                }) {
                    self.queue(&root.id)?;
                    response.roots.push(search::root_info(root));
                }
                if response.roots.is_empty() {
                    return Err(Failure("not_found", "no approved roots match"));
                }
            }
            _ => unreachable!(),
        }
        Ok(response)
    }

    fn queue(&mut self, root: &str) -> sqlite::Result<()> {
        if self.scanner.as_ref().is_some_and(|s| s.root.id == root) {
            self.retry_scans.insert(root.into());
        } else {
            self.db.run(
                "UPDATE jobs SET state='queued' WHERE root=?1 AND state!='cancelled'",
                &[Text(root)],
            )?;
        }
        Ok(())
    }

    fn step(&mut self) -> sqlite::Result<bool> {
        crate::inference::prune();
        let roots = catalog::roots(&self.db)?;
        let room = self.storage.room(WRITE_RESERVE);
        self.events(&roots, room)?;
        let reason = if !room {
            "quota"
        } else if self.paused {
            "user"
        } else {
            let condition = self.power.reason();
            if condition == "battery" && self.battery_enabled {
                ""
            } else {
                condition
            }
        };
        *self.storage.enrichment_pause.write().unwrap() = reason;
        if !reason.is_empty() {
            self.enricher.cancel();
            self.vectors.cancel();
        }
        if !room {
            self.storage.write_paused.store(true, Ordering::Relaxed);
        }
        if !room {
            if let Some(scan) = self.scanner.take() {
                catalog::state(
                    &self.db,
                    &scan.root.id,
                    "quota",
                    "retryable",
                    scan.watched,
                    true,
                )?;
            }
            self.db.exec(
                "UPDATE roots SET coverage='quota' WHERE id IN
                (SELECT root FROM jobs WHERE state='queued') AND coverage!='quota'",
            )?;
            return Ok(false);
        }
        if self.reconcile_after_failure {
            self.db
                .exec("UPDATE jobs SET state='queued' WHERE state!='cancelled'")?;
            self.reconcile_after_failure = false;
            return Ok(true);
        }
        if let Some(root) = roots.iter().find(|r| r.coverage == "revoked") {
            catalog::purge_revoke(&self.db, &root.id)?;
        }
        let git = if self.enricher.busy() || self.vectors.busy() {
            false
        } else {
            self.git.step(&self.db, &roots)?
        };
        let enriching = !self.git.busy()
            && !self.vectors.busy()
            && self.enricher.step(&self.db, &roots, !reason.is_empty())?;
        let vectorizing = !self.git.busy()
            && !self.enricher.busy()
            && self
                .vectors
                .step(&self.storage, &self.db, &roots, !reason.is_empty())?;
        let projecting = self.project()?;
        self.storage.write_paused.store(false, Ordering::Relaxed);
        if self.scanner.is_none() {
            let due = roots.iter().find(|r| {
                r.coverage != "revoked"
                    && (r.job == "queued"
                        || catalog::now() - r.last_scan
                            >= if r.job == "retryable" {
                                5
                            } else if r.poll || r.coverage == "polling" {
                                self.poll.min(15) as i64
                            } else {
                                self.poll as i64
                            })
            });
            if let Some(root) = due {
                self.scanner = Scanner::new(&self.db, root.clone(), &mut self.watches)?;
            }
        }
        if let Some(mut scan) = self.scanner.take() {
            match scan.step(&self.db, &mut self.watches) {
                Ok(true) => self.scanner = Some(scan),
                Ok(false) => {
                    if self.retry_scans.remove(&scan.root.id) {
                        self.queue(&scan.root.id)?;
                    }
                }
                Err(err) => {
                    self.scanner = Some(scan);
                    return Err(err);
                }
            }
            return Ok(true);
        }
        Ok(git
            || enriching
            || vectorizing
            || projecting
            || roots.iter().any(|r| r.coverage == "revoked"))
    }

    fn project(&mut self) -> sqlite::Result<bool> {
        if self.projector.is_none() {
            self.projector = Some(Projector::open(&self.storage)?);
        }
        let projector = self.projector.as_mut().unwrap();
        let target = projector.sequence().saturating_add(PROJECT_BATCH);
        if self.scanner.is_some()
            && self.last_projection.elapsed() < Duration::from_millis(220)
            && self.db.scalar(
                "SELECT EXISTS(SELECT 1 FROM changes WHERE seq>=?1)",
                &[crate::sqlite::Value::Int(target)],
            )? == 0
        {
            return Ok(false);
        }
        self.last_projection = Instant::now();
        match projector.advance(&self.db, &self.storage, PROJECT_BATCH) {
            Ok(busy) => Ok(projector.compact(&self.storage)? || busy),
            Err(sqlite::Error(11 | 26)) => {
                *self.storage.snapshot.write().unwrap() = None;
                self.projector = None;
                crate::projection::remove_projection(&self.storage.cache.join("tantivy"))?;
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    fn events(&mut self, roots: &[Root], room: bool) -> sqlite::Result<()> {
        let events = self.watches.drain();
        if events.overflow {
            self.db
                .exec("UPDATE settings SET value=value+1 WHERE key='watch_overflows'")?;
            for root in roots.iter().filter(|root| root.coverage != "revoked") {
                self.queue(&root.id)?;
            }
            catalog::bump_policy(&self.db)?;
        }
        let mut dirty = events.dirty;
        for (root_id, old, new) in events.moves {
            let Some(root) = roots
                .iter()
                .find(|r| r.id == root_id && r.coverage != "revoked")
            else {
                continue;
            };
            if !room
                || self
                    .scanner
                    .as_ref()
                    .is_some_and(|scan| scan.root.id == root_id)
            {
                dirty.insert(root_id);
                continue;
            }
            if let Ok(dir) = root.open() {
                if matches!(policy::path_allowed(&dir, &new), Ok(true)) {
                    if let Ok(meta) =
                        linux::open_beneath(&dir, &new, false).and_then(|f| f.metadata())
                    {
                        if meta.is_file() {
                            catalog::move_file(&self.db, &root_id, &old, &new, meta.into())?;
                        }
                    }
                }
                refresh_file(&self.db, root, &dir, &old)?;
                refresh_file(&self.db, root, &dir, &new)?;
            } else {
                dirty.insert(root_id);
            }
        }
        for (root_id, relative) in events.changed {
            if dirty.contains(&root_id) {
                continue;
            }
            let Some(root) = roots
                .iter()
                .find(|r| r.id == root_id && r.coverage != "revoked")
            else {
                continue;
            };
            if !room
                || self
                    .scanner
                    .as_ref()
                    .is_some_and(|scan| scan.root.id == root_id)
            {
                dirty.insert(root_id);
                continue;
            }
            match root.open() {
                Ok(dir) => refresh_file(&self.db, root, &dir, &relative)?,
                Err(_) => {
                    dirty.insert(root_id);
                }
            }
        }
        if !dirty.is_empty() {
            catalog::bump_policy(&self.db)?;
        }
        for id in dirty {
            self.queue(&id)?;
        }
        Ok(())
    }
}

fn refresh_file(db: &Db, root: &Root, dir: &File, relative: &Path) -> sqlite::Result<()> {
    let entry = (|| -> io::Result<Option<(File, Stamp)>> {
        if !policy::path_allowed(dir, relative)? {
            return Ok(None);
        }
        let file = linux::open_beneath(dir, relative, false)?;
        let meta = file.metadata()?;
        Ok(meta.is_file().then(|| (file, meta.into())))
    })();
    let (file, stamp) = match entry {
        Ok(Some(file)) => file,
        Ok(None) => return catalog::drop_file(db, &root.id, relative),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) || matches!(err.raw_os_error(), Some(18 | 40)) =>
        {
            return catalog::drop_file(db, &root.id, relative);
        }
        Err(_) => return Ok(()),
    };
    if catalog::known(db, &root.id, relative, stamp)? {
        return Ok(());
    }
    let mut item = ScanEntry::new(relative.to_owned(), stamp);
    let mut budget = if policy::body_allowed(item.kind) {
        catalog::lease_reads(db, root, root.generation, std::iter::once(&item))?;
        catalog::body_budget(db, &root.id)?
    } else {
        0
    };
    match item.extract(&file, &mut budget) {
        Ok(()) if current_file(dir, &item) => catalog::save(db, root, root.generation, &[item]),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            catalog::drop_file(db, &root.id, relative)
        }
        _ => db.run(
            "UPDATE jobs SET state='queued' WHERE root=?1",
            &[Text(&root.id)],
        ),
    }
}

fn current_file(root: &File, entry: &ScanEntry) -> bool {
    if !matches!(policy::path_allowed(root, &entry.relative), Ok(true)) {
        return false;
    }
    linux::open_beneath(root, &entry.relative, false)
        .and_then(|file| file.metadata())
        .map(|meta| meta.is_file() && Stamp::from(meta) == entry.stamp)
        .unwrap_or(false)
}

struct Frame {
    relative: PathBuf,
    entries: ReadDir,
    rules: usize,
}

struct Scanner {
    root: Root,
    dir: File,
    stack: Vec<Frame>,
    rules: Rules,
    generation: i64,
    budget: i64,
    watched: i64,
    watch_gap: bool,
    incomplete: bool,
}

impl Scanner {
    fn new(db: &Db, root: Root, watches: &mut Watcher) -> sqlite::Result<Option<Self>> {
        let dir = match root.open() {
            Ok(file) => file,
            Err(_) => {
                watches.remove_root(&root.id);
                catalog::state(db, &root.id, "unavailable", "retryable", 0, true)?;
                return Ok(None);
            }
        };
        let generation = root.generation + 1;
        db.run(
            "UPDATE roots SET scan_gen=?2 WHERE id=?1",
            &[Text(&root.id), Int(generation)],
        )?;
        catalog::state(db, &root.id, "scanning", "leased", 0, false)?;
        let budget = catalog::body_budget(db, &root.id)?;
        watches.remove_root(&root.id);
        let mut scan = Self {
            root,
            dir,
            stack: Vec::new(),
            rules: Rules::default(),
            generation,
            budget,
            watched: 0,
            watch_gap: false,
            incomplete: false,
        };
        if let Ok(fd) = scan.dir.try_clone() {
            scan.push(PathBuf::new(), &fd, watches);
        } else {
            scan.incomplete = true;
        }
        Ok(Some(scan))
    }

    fn push(&mut self, relative: PathBuf, dir: &File, watches: &mut Watcher) {
        if !self.root.poll && watches.add(&self.root.id, &relative, dir) {
            self.watched += 1;
        } else {
            self.watch_gap = true;
        }
        if let Ok(mark) = self.rules.descend(dir, &relative) {
            if let Ok(entries) = fs::read_dir(linux::fd_path(dir)) {
                self.stack.push(Frame {
                    relative,
                    entries,
                    rules: mark,
                });
                return;
            }
            self.rules.ascend(mark);
        }
        self.incomplete = true;
    }

    fn step(&mut self, db: &Db, watches: &mut Watcher) -> sqlite::Result<bool> {
        if self.root.open().is_err() {
            catalog::state(db, &self.root.id, "unavailable", "retryable", 0, true)?;
            return Ok(false);
        }
        let mut entries = Vec::new();
        let mut reads = Vec::new();
        let mut accumulated = 0;
        let started = Instant::now();
        for _ in 0..BATCH {
            let Some(frame) = self.stack.last_mut() else {
                break;
            };
            let entry = match frame.entries.next() {
                Some(Ok(entry)) => entry,
                Some(Err(_)) => {
                    self.incomplete = true;
                    continue;
                }
                None => {
                    self.rules.ascend(frame.rules);
                    self.stack.pop();
                    continue;
                }
            };
            if entry.file_name() == ".git"
                && entry
                    .file_type()
                    .is_ok_and(|ty| ty.is_dir() || ty.is_file())
            {
                crate::git::discover(db, &self.root, &frame.relative, self.generation)?;
            }
            let relative = frame.relative.join(entry.file_name());
            let Ok(ty) = entry.file_type() else {
                self.incomplete = true;
                continue;
            };
            if ty.is_symlink() || !self.rules.allowed(&relative, ty.is_dir()) {
                continue;
            }
            if relative.as_os_str().as_bytes().len()
                + self.root.path.as_os_str().as_bytes().len()
                + 1
                > 4095
                || relative.components().count() >= 64
            {
                self.incomplete = true;
                continue;
            }
            let file = match linux::open_beneath(&self.dir, &relative, ty.is_dir()) {
                Ok(file) => file,
                Err(err) if matches!(err.raw_os_error(), Some(18 | 40)) => continue,
                Err(_) => {
                    self.incomplete = true;
                    continue;
                }
            };
            if ty.is_dir() {
                self.push(relative, &file, watches);
                continue;
            }
            let Ok(meta) = file.metadata() else {
                self.incomplete = true;
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let stamp = Stamp::from(meta);
            let mut item = ScanEntry::new(relative, stamp);
            if !catalog::known(db, &self.root.id, &item.relative, stamp)? {
                if policy::body_allowed(item.kind) {
                    if stamp.size <= catalog::TEXT_LIMIT as i64 {
                        accumulated += stamp.size as usize;
                    }
                    reads.push((entries.len(), file));
                } else if item.extract(&file, &mut self.budget).is_err() {
                    continue;
                }
            }
            entries.push(item);
            if accumulated > 512 * 1024 || started.elapsed() >= Duration::from_millis(45) {
                break;
            }
        }
        if !reads.is_empty() {
            catalog::lease_reads(
                db,
                &self.root,
                self.generation,
                reads.iter().map(|(index, _)| &entries[*index]),
            )?;
            let mut skipped = BTreeSet::new();
            for (index, file) in reads {
                let item = &mut entries[index];
                if !matches!(policy::path_allowed(&self.dir, &item.relative), Ok(true)) {
                    skipped.insert(item.relative.clone());
                } else if let Err(error) = item.extract(&file, &mut self.budget) {
                    self.incomplete |= error.kind() != io::ErrorKind::PermissionDenied;
                    skipped.insert(item.relative.clone());
                } else if !current_file(&self.dir, item) {
                    self.incomplete = true;
                    skipped.insert(item.relative.clone());
                }
            }
            entries.retain(|entry| !skipped.contains(&entry.relative));
        }
        if !entries.is_empty() {
            catalog::save(db, &self.root, self.generation, &entries)?;
        }
        if !self.stack.is_empty() {
            return Ok(true);
        }
        if !self.incomplete {
            let params = &[Text(&self.root.id), Int(self.generation)];
            let left = db.scalar(
                "SELECT EXISTS(SELECT 1 FROM files WHERE root=?1 AND seen<>?2)",
                params,
            )?;
            if left != 0 {
                db.run(
                    "DELETE FROM files WHERE id IN (SELECT id FROM files
                    WHERE root=?1 AND seen<>?2 ORDER BY id LIMIT 1024)",
                    params,
                )?;
                return Ok(true);
            }
        }
        if !self.incomplete {
            if !self.incomplete {
                db.run(
                    "DELETE FROM repositories WHERE root=?1 AND seen<>?2",
                    &[Text(&self.root.id), Int(self.generation)],
                )?;
            }
            catalog::finish_scan(db, &self.root, self.generation)?;
        }
        let (coverage, job) = if self.incomplete {
            ("partial", "retryable")
        } else if self.watch_gap {
            ("polling", "succeeded")
        } else {
            ("current", "succeeded")
        };
        catalog::state(db, &self.root.id, coverage, job, self.watched, true)?;
        Ok(false)
    }
}

const CHANGED: u32 = 0x0000_0002 | 0x0000_0004 | 0x0000_0008 | 0x0000_0100 | 0x0000_0200;
const FROM: u32 = 0x40;
const TO: u32 = 0x80;
const SELF: u32 = 0x400 | 0x800 | 0x2000;
const OVERFLOW: u32 = 0x4000;
const IGNORED: u32 = 0x8000;
const DIR: u32 = 0x4000_0000;

extern "C" {
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, path: *const c_char, mask: u32) -> i32;
    fn inotify_rm_watch(fd: i32, wd: i32) -> i32;
}

struct Watcher {
    fd: Option<File>,
    dirs: HashMap<i32, (String, PathBuf)>,
    from: HashMap<u32, (String, PathBuf, Instant)>,
    max: usize,
}

#[derive(Default)]
struct Events {
    overflow: bool,
    dirty: BTreeSet<String>,
    changed: BTreeSet<(String, PathBuf)>,
    moves: Vec<(String, PathBuf, PathBuf)>,
}

impl Watcher {
    fn new(max: usize) -> Self {
        let raw = unsafe { inotify_init1(0o2000000 | 0o4000) };
        Self {
            fd: (raw >= 0).then(|| unsafe { File::from_raw_fd(raw) }),
            dirs: HashMap::new(),
            from: HashMap::new(),
            max,
        }
    }

    fn add(&mut self, root: &str, relative: &Path, dir: &File) -> bool {
        let Some(file) = &self.fd else { return false };
        if self.dirs.len() >= self.max {
            return false;
        }
        let path = CString::new(linux::fd_path(dir).as_os_str().as_bytes()).unwrap();
        let wd = unsafe {
            inotify_add_watch(
                file.as_raw_fd(),
                path.as_ptr(),
                CHANGED | FROM | TO | SELF | 0x0100_0000,
            )
        };
        if wd < 0 {
            return false;
        }
        self.dirs.insert(wd, (root.into(), relative.to_owned()));
        true
    }

    fn remove_root(&mut self, root: &str) {
        let Some(file) = &self.fd else { return };
        self.dirs.retain(|wd, (owner, _)| {
            if owner != root {
                return true;
            }
            unsafe { inotify_rm_watch(file.as_raw_fd(), *wd) };
            false
        });
        self.from.retain(|_, (owner, _, _)| owner != root);
    }

    fn drain(&mut self) -> Events {
        let mut events = Events::default();
        let mut buffer = [0; 8192];
        for _ in 0..4 {
            let Some(fd) = &mut self.fd else { break };
            let read = match fd.read(&mut buffer) {
                Ok(n) if n != 0 => n,
                _ => break,
            };
            let mut offset = 0;
            while offset + 16 <= read {
                let int =
                    |i| u32::from_ne_bytes(buffer[offset + i..offset + i + 4].try_into().unwrap());
                let (wd, mask, cookie, len) = (int(0) as i32, int(4), int(8), int(12) as usize);
                if offset + 16 + len > read {
                    events.overflow = true;
                    break;
                }
                let name = &buffer[offset + 16..offset + 16 + len];
                let n = name.iter().position(|b| *b == 0).unwrap_or(len);
                self.event(&mut events, wd, mask, cookie, OsStr::from_bytes(&name[..n]));
                offset += 16 + len;
            }
        }
        self.from.retain(|_, (root, path, when)| {
            if when.elapsed() < Duration::from_millis(120) {
                return true;
            }
            events.changed.insert((root.clone(), path.clone()));
            false
        });
        events
    }

    fn event(&mut self, out: &mut Events, wd: i32, mask: u32, cookie: u32, name: &OsStr) {
        if mask & OVERFLOW != 0 {
            out.overflow = true;
            self.from.clear();
            return;
        }
        let Some((root, parent)) = self.dirs.get(&wd).cloned() else {
            return;
        };
        let relative = parent.join(name);
        if mask & IGNORED != 0 {
            self.dirs.remove(&wd);
        }
        if mask & (SELF | DIR | IGNORED) != 0 || policy::is_rule_file(&relative) {
            if name.is_empty() || !policy::protected(name) {
                out.dirty.insert(root);
            }
        } else if mask & FROM != 0 && cookie != 0 {
            if self.from.len() >= 4096 {
                out.overflow = true;
                self.from.clear();
            }
            self.from.insert(cookie, (root, relative, Instant::now()));
        } else if mask & TO != 0 && cookie != 0 {
            match self.from.remove(&cookie) {
                Some((owner, old, _)) if owner == root => out.moves.push((root, old, relative)),
                Some((owner, old, _)) => {
                    out.changed.insert((owner, old));
                    out.changed.insert((root, relative));
                }
                None => {
                    out.changed.insert((root, relative));
                }
            }
        } else if !name.is_empty() && !policy::protected(name) {
            out.changed.insert((root, relative));
        }
    }
}

#[cfg(feature = "pipe-tests")]
pub(crate) fn test_crash(point: &str) {
    if env::var("DEVATLAS_TEST_CRASH").as_deref() == Ok(point) {
        extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        unsafe { kill(std::process::id() as i32, 9) };
    }
}

#[cfg(not(feature = "pipe-tests"))]
pub(crate) fn test_crash(_: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_expires_only_the_selected_request() {
        let selected = Arc::new(AtomicBool::new(false));
        let other = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(HashMap::from([
            (41, selected.clone()),
            (42, other.clone()),
        ])));
        let storage = Storage {
            dir: PathBuf::new(),
            cache: PathBuf::new(),
            limit: 0,
            write_paused: Default::default(),
            enrichment_pause: Default::default(),
            snapshot: Default::default(),
        };
        let (send, _) = mpsc::sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(5);
        let request = Request {
            op: ipc::CANCEL,
            hit: "41".into(),
            ..Request::default()
        };
        dispatch(None, &request, &storage, &send, &requests).unwrap();
        assert!(RequestBudget {
            deadline,
            token: selected,
            peer: None
        }
        .expired());
        assert!(!RequestBudget {
            deadline,
            token: other,
            peer: None
        }
        .expired());
    }
}

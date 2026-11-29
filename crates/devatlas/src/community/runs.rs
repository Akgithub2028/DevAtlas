use super::{artifacts, capture, repository, store, tools};
use crate::{catalog, ipc::Locations, linux};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::process::ExitStatusExt},
    process::Command,
    time::Instant,
};

const MAX_PATHS: usize = 32;
const MAX_HASH_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Version {
    pub digest: String,
    pub bytes: u64,
    pub dev: i64,
    pub ino: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}

pub(super) fn version(root: &File, path: &str) -> io::Result<Version> {
    version_bounded(root, path, MAX_HASH_BYTES)
}

pub(super) fn version_bounded(root: &File, path: &str, max_bytes: u64) -> io::Result<Version> {
    let file = store::file(root, path, false)?;
    let first = linux::Stamp::from(file.metadata()?);
    if first.size as u64 > max_bytes {
        return Err(store::error("file exceeds hashing budget"));
    }
    let mut hash = blake3::Hasher::new();
    let bytes = io::copy(
        &mut io::Read::take(linux::readable(&file)?, max_bytes + 1),
        &mut hash,
    )?;
    let current = store::file(root, path, false)?;
    if bytes != first.size as u64
        || linux::Stamp::from(file.metadata()?) != first
        || linux::Stamp::from(current.metadata()?) != first
    {
        return Err(store::error("file changed during hashing"));
    }
    Ok(Version {
        digest: hash.finalize().to_hex().to_string(),
        bytes,
        dev: first.dev,
        ino: first.ino,
        mtime_ns: first.mtime,
        ctime_ns: first.ctime,
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Observation {
    pub path: String,
    pub before: Option<Version>,
    pub after: Option<Version>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Run {
    pub schema: u32,
    pub id: String,
    pub root: String,
    pub cwd: String,
    pub state: String,
    pub started_utc_ms: i64,
    pub ended_utc_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    #[serde(default)]
    pub context: Context,
    pub inputs: Vec<Observation>,
    pub outputs: Vec<Observation>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(super) struct Context {
    pub repository: Option<repository::Revision>,
    pub lockfiles: Vec<Observation>,
    pub program_family: Option<String>,
    pub argv_items: usize,
    pub trusted_runtime_version: Option<String>,
    pub environment_references: Vec<String>,
}

fn context(root: &catalog::Root, dir: &File, cwd: &str, argv: &[OsString]) -> Context {
    let family = std::path::Path::new(&argv[0])
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|name| {
            [
                "sh", "bash", "cargo", "rustc", "python3", "node", "git", "make",
            ]
            .contains(name)
        });
    let runtime = family
        .filter(|name| ["python3", "node", "git", "rustc"].contains(name))
        .and_then(|name| {
            let absolute = format!("/usr/bin/{name}");
            // A version probe describes only this fixed system runtime.
            if argv[0] != absolute.as_str() {
                return None;
            }
            let output =
                tools::bounded(Command::new(absolute).env_clear().arg("--version"), 2, 256).ok()?;
            let text = std::str::from_utf8(&output.bytes).ok()?.trim();
            (output.status.success() && !text.chars().any(char::is_control))
                .then(|| text.to_owned())
        });
    let names = [
        "Cargo.lock",
        "package-lock.json",
        "pnpm-lock.yaml",
        "yarn.lock",
        "uv.lock",
        "poetry.lock",
        "pixi.lock",
        "requirements.txt",
        "go.sum",
    ];
    let lockfiles = names
        .into_iter()
        .filter_map(|name| {
            let path = if cwd == "." {
                name.into()
            } else {
                format!("{cwd}/{name}")
            };
            let before = Some(version(dir, &path).ok()?);
            Some(Observation {
                path,
                before,
                after: None,
            })
        })
        .collect();
    Context {
        repository: repository::Repository::find(root, cwd)
            .and_then(|repo| repo.revision())
            .ok(),
        lockfiles,
        program_family: family.map(str::to_owned),
        argv_items: argv.len(),
        trusted_runtime_version: runtime,
        environment_references: ["VIRTUAL_ENV", "CONDA_PREFIX", "PIXI_ENVIRONMENT_NAME"]
            .into_iter()
            .filter(|name| std::env::var_os(name).is_some())
            .map(str::to_owned)
            .collect(),
    }
}

struct Options {
    root: String,
    cwd: String,
    inputs: Vec<String>,
    outputs: Vec<String>,
    argv: Vec<OsString>,
    artifacts: Option<bool>,
    capture: bool,
}

impl Options {
    fn parse(args: Vec<OsString>) -> io::Result<Self> {
        let Some(separator) = args.iter().position(|arg| arg == "--") else {
            return Err(store::error("run requires argv after --"));
        };
        if separator + 1 == args.len() || separator % 2 != 0 {
            return Err(store::error("expected run --root ID [--cwd DIR] [--input FILE] [--output FILE] -- PROGRAM [ARGS]"));
        }
        let mut options = Self {
            root: String::new(),
            cwd: ".".into(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            argv: args[separator + 1..].to_vec(),
            artifacts: None,
            capture: false,
        };
        for args in args[..separator].as_chunks::<2>().0 {
            let value = args[1]
                .to_str()
                .ok_or_else(|| store::error("run scope must be UTF-8"))?;
            match args[0].to_str() {
                Some("--root") => options.root = value.into(),
                Some("--cwd") => options.cwd = value.into(),
                Some("--input") => options.inputs.push(value.into()),
                Some("--output") => options.outputs.push(value.into()),
                Some("--capture") if value == "terminal" => options.capture = true,
                Some("--artifacts") => {
                    options.artifacts = Some(match value {
                        "on" => false,
                        "notebook" => true,
                        _ => return Err(store::error("expected --artifacts on or notebook")),
                    })
                }
                _ => return Err(store::error("unknown run option")),
            }
        }
        if options.inputs.len() + options.outputs.len() > MAX_PATHS {
            return Err(store::error("too many paths declared for this run"));
        }
        Ok(options)
    }
}

fn observe(dir: &File, paths: Vec<String>, required: bool) -> io::Result<Vec<Observation>> {
    paths
        .into_iter()
        .map(|path| {
            let before = match version(dir, &path) {
                Ok(version) => Some(version),
                Err(err) if !required && err.kind() == io::ErrorKind::NotFound => {
                    // Only the leaf may be missing. Resolve and authorize the parent separately.
                    if !store::relative(&path, false) {
                        return Err(store::error("invalid output path"));
                    }
                    let parent = path.rsplit_once('/').map_or(".", |(parent, _)| parent);
                    store::file(dir, parent, true)?;
                    store::allowed(dir, &path, false)?;
                    None
                }
                Err(err) => return Err(err),
            };
            Ok(Observation {
                path,
                before,
                after: None,
            })
        })
        .collect()
}

static CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static PENDING: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

extern "C" fn forward(signal: i32, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    use std::sync::atomic::Ordering::Relaxed;
    // The terminal already signals both members of the foreground group.
    if unsafe { (*info).si_code } == libc::SI_KERNEL {
        return;
    }
    PENDING.store(signal, Relaxed);
    let pid = CHILD.load(Relaxed);
    if pid > 0 {
        unsafe { libc::kill(pid, signal) };
    }
}

struct Signals(Vec<(i32, libc::sigaction)>);

impl Signals {
    fn install() -> io::Result<Self> {
        let mut previous = Self(Vec::new());
        for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP] {
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                let mut old = std::mem::zeroed();
                action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
                action.sa_sigaction = forward as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, &mut old) != 0 {
                    return Err(io::Error::last_os_error());
                }
                previous.0.push((signal, old));
            }
        }
        Ok(previous)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        CHILD.store(0, std::sync::atomic::Ordering::Relaxed);
        for (signal, action) in &self.0 {
            unsafe { libc::sigaction(*signal, action, std::ptr::null_mut()) };
        }
    }
}

pub(super) fn execute(locations: &Locations, args: Vec<OsString>) -> io::Result<i32> {
    let options = Options::parse(args)?;
    let root = store::root(locations, &options.root)?;
    let dir = root.open()?;
    let cwd = store::file(&dir, &options.cwd, true)?;
    let db = store::open(locations)?;
    recover(locations, &db)?;
    let id = catalog::random_id()?;
    let lock_path = locations.state.join(format!("run-{id}.lock"));
    let lease = store::lock(&lock_path)?;
    let mut run = Run {
        schema: 1,
        id,
        root: options.root,
        context: context(&root, &dir, &options.cwd, &options.argv),
        cwd: options.cwd,
        state: "started".into(),
        started_utc_ms: store::timestamp(),
        ended_utc_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        inputs: observe(&dir, options.inputs, true)?,
        outputs: observe(&dir, options.outputs, false)?,
    };
    let mut recorder = options
        .capture
        .then(|| capture::Recorder::start(locations, &run.id))
        .transpose()?;
    let signals = Signals::install()?;
    let token = options
        .artifacts
        .map(|notebook| artifacts::issue(&db, &run.id, notebook))
        .transpose()?;
    store::insert(&db, "run", &run.root, &run.id, &run)?;
    eprintln!("devatlas run {}", run.id);
    let started = Instant::now();
    let result = execute_child(&cwd, &options.argv, token.as_deref(), recorder.as_mut());
    if token.is_some() && artifacts::close(&db, &run.id).is_err() {
        eprintln!("devatlas: could not close the run registration token");
    }
    run.ended_utc_ms = Some(store::timestamp());
    run.duration_ms = Some(started.elapsed().as_millis() as u64);
    if let Ok(status) = result {
        run.state = "completed".into();
        run.exit_code = status.code();
        run.signal = status.signal();
    } else {
        run.state = "launch_or_wait_failed".into();
    }
    if let Ok(current) = store::root(locations, &run.root).and_then(|root| root.open()) {
        for item in run.inputs.iter_mut().chain(&mut run.outputs) {
            item.after = version(&current, &item.path).ok();
        }
    }
    let saved = store::replace(&db, "run", &run.id, &run);
    if let Some(recorder) = recorder {
        if recorder.finish(&run).is_err() {
            eprintln!("devatlas: private capture could not be saved");
        }
    }
    if saved.is_ok() {
        let _ = fs::remove_file(&lock_path);
    }
    drop(lease);
    drop(signals);
    if saved.is_err() {
        eprintln!("devatlas: could not finalize the run record");
    }
    let status = result?;
    if let Some(signal) = status.signal() {
        // Preserve the subprocess's wait status for callers of this supervisor.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        return Ok(128 + signal);
    }
    Ok(status.code().unwrap_or(1))
}

fn execute_child(
    cwd: &File,
    argv: &[OsString],
    token: Option<&str>,
    mut recorder: Option<&mut capture::Recorder>,
) -> io::Result<std::process::ExitStatus> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut command = Command::new(&argv[0]);
    command.env_remove("DEVATLAS_RUN_TOKEN");
    if let Some(token) = token {
        command.env("DEVATLAS_RUN_TOKEN", token);
    }
    if let Some(recorder) = &recorder {
        recorder.configure(&mut command);
    }
    let mut child = command
        .args(&argv[1..])
        .current_dir(format!("/proc/self/fd/{}", cwd.as_raw_fd()))
        .spawn()?;
    if let Some(recorder) = recorder.take() {
        recorder.attach(&mut child);
    }
    let pid = child.id() as i32;
    CHILD.store(pid, Relaxed);
    let signal = PENDING.swap(0, Relaxed);
    if signal != 0 {
        unsafe { libc::kill(pid, signal) };
    }
    let result = child.wait();
    CHILD.store(0, Relaxed);
    result
}

pub(super) fn recover(locations: &Locations, db: &crate::sqlite::Db) -> io::Result<()> {
    let mut row = db.prepare(
        "SELECT id FROM records WHERE kind='run' AND json_extract(CAST(body AS TEXT),'$.state')='started'",
    )?;
    while row.next()? {
        let id = row.text(0);
        let path = locations.state.join(format!("run-{id}.lock"));
        let Ok(_lease) = store::lock(&path) else {
            continue;
        };
        let mut run: Run = store::get(db, "run", &id)?;
        if run.state == "started" {
            artifacts::close(db, &id)?;
            run.state = "interrupted".into();
            store::replace(db, "run", &id, &run)?;
        }
        let _ = fs::remove_file(path);
    }
    Ok(())
}

pub(super) fn list(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let [root] = args.as_slice() else {
        return Err(store::error("usage: devatlas runs ROOT_ID"));
    };
    let root = root
        .to_str()
        .ok_or_else(|| store::error("invalid root ID"))?;
    let dir = store::root(locations, root)?.open()?;
    let db = store::open(locations)?;
    recover(locations, &db)?;
    let mut rows = store::list::<Run>(&db, "run", root, 40)?;
    rows.retain_mut(|run| {
        run.context
            .lockfiles
            .retain(|item| store::allowed(&dir, &item.path, false).is_ok());
        run.inputs
            .retain(|item| store::allowed(&dir, &item.path, false).is_ok());
        run.outputs
            .retain(|item| store::allowed(&dir, &item.path, false).is_ok());
        store::allowed(&dir, &run.cwd, true).is_ok()
    });
    store::print(&rows)
}

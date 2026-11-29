use super::{runs::Run, store, vault};
use crate::{catalog, extract, ipc::Locations, linux, policy};
use std::{
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

pub(super) struct Recorder {
    state: PathBuf,
    locations: Locations,
    finished: Arc<AtomicBool>,
    streams: Vec<thread::JoinHandle<Vec<u8>>>,
}

impl Recorder {
    pub fn start(locations: &Locations, id: &str) -> io::Result<Self> {
        if !vault::unlocked(locations) {
            return Err(store::error(
                "unlock the private vault before capturing a run",
            ));
        }
        let state = path(locations, id);
        fs::write(&state, "active")?;
        Ok(Self {
            state,
            locations: locations.clone(),
            finished: Arc::new(AtomicBool::new(false)),
            streams: Vec::new(),
        })
    }

    pub fn configure(&self, command: &mut Command) {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }

    pub fn attach(&mut self, child: &mut Child) {
        self.streams
            .push(self.reader(child.stdout.take().unwrap(), false));
        self.streams
            .push(self.reader(child.stderr.take().unwrap(), true));
    }

    fn reader<T: Read + std::os::fd::AsRawFd + Send + 'static>(
        &self,
        mut from: T,
        stderr: bool,
    ) -> thread::JoinHandle<Vec<u8>> {
        let active = self.state.clone();
        let finished = self.finished.clone();
        let locations = self.locations.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut buffer = [0; 8192];
            let mut drained = None;
            if unsafe { libc::fcntl(from.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return bytes;
            }
            loop {
                if finished.load(Ordering::Relaxed) {
                    let since = drained.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_millis(200) {
                        break;
                    }
                }
                match from.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let output = &buffer[..count];
                        if stderr {
                            let _ = io::stderr().write_all(output);
                        } else {
                            let _ = io::stdout().write_all(output);
                            let _ = io::stdout().flush();
                        }
                        if bytes.len() < vault::TEXT_LIMIT / 2
                            && vault::unlocked(&locations)
                            && fs::read_to_string(&active)
                                .as_deref()
                                .is_ok_and(|state| state == "active")
                        {
                            let room = vault::TEXT_LIMIT / 2 - bytes.len();
                            bytes.extend_from_slice(&output[..room.min(count)]);
                        }
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        if drained.is_some() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            bytes
        })
    }

    pub fn finish(mut self, run: &Run) -> io::Result<()> {
        self.finished.store(true, Ordering::Relaxed);
        let mut text = String::new();
        for stream in self.streams.drain(..) {
            let bytes = stream
                .join()
                .map_err(|_| store::error("terminal capture worker failed"))?;
            text.push_str(&redact(&self.locations, &bytes));
            text.push('\n');
        }
        text.truncate(text.floor_char_boundary(vault::TEXT_LIMIT));
        if text.trim().is_empty() || !vault::unlocked(&self.locations) {
            return Ok(());
        }
        let id = catalog::random_id()?;
        vault::record(
            &self.locations,
            vault::Capture {
                id: &id,
                root: &run.root,
                kind: "terminal",
                cwd: &run.cwd,
                source: &run.id,
                text: &text,
                image: &[],
            },
        )
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.finished.store(true, Ordering::Relaxed);
        let _ = fs::remove_file(&self.state);
    }
}

fn path(locations: &Locations, id: &str) -> PathBuf {
    locations.runtime.join(format!("terminal-{id}.state"))
}

pub(super) fn redact(_locations: &Locations, bytes: &[u8]) -> String {
    // Consume escape-control sequences before matching whole lines.
    #[derive(PartialEq)]
    enum State {
        Text,
        Escape,
        Csi,
        String,
        StringEscape,
    }
    let mut state = State::Text;
    let mut clean = Vec::new();
    for &byte in bytes {
        state = match state {
            State::Text if byte == 27 => State::Escape,
            State::Text => {
                if byte >= 32 || byte == b'\n' || byte == b'\t' {
                    clean.push(byte);
                }
                State::Text
            }
            State::Escape if byte == b'[' => State::Csi,
            State::Escape if matches!(byte, b']' | b'P' | b'_' | b'^' | b'X') => State::String,
            State::Escape => State::Text,
            State::Csi if (0x40..=0x7e).contains(&byte) => State::Text,
            State::Csi => State::Csi,
            State::String if byte == 7 => State::Text,
            State::String if byte == 27 => State::StringEscape,
            State::String => State::String,
            State::StringEscape if byte == b'\\' => State::Text,
            State::StringEscape => State::String,
        };
    }
    String::from_utf8_lossy(&clean)
        .lines()
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            let credential = [
                "password",
                "passwd",
                "token",
                "secret",
                "authorization",
                "api_key",
                "apikey",
                "private key",
                "credential",
                "bearer ",
                "://",
                "github_pat_",
                "ghp_",
                "akia",
                "sk-",
            ]
            .iter()
            .any(|term| lower.contains(term));
            let protected = line
                .split(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '/' | '\\' | ':' | '=' | '\'' | '"' | ',' | '(' | ')')
                })
                .any(|part| policy::protected(part.as_ref()));
            if credential || protected || line.chars().any(|c| c.is_control() && c != '\t') {
                "[redacted line]"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn import_image(locations: &Locations, root: &str, path: &str) -> io::Result<()> {
    if !vault::unlocked(locations) {
        return Err(store::error("capture vault is locked"));
    }
    store::root(locations, root)?.open()?;
    let path = Path::new(path);
    if !path.is_absolute()
        || !path.components().all(|part| {
            matches!(part, std::path::Component::RootDir)
                || matches!(part, std::path::Component::Normal(value) if !policy::protected(value))
        })
        || !extract::supported("image", path)
    {
        return Err(store::error("select an approved absolute image file"));
    }
    let parent = linux::open_root(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let selected = linux::open_beneath(
        &parent,
        Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?),
        false,
    )?;
    let bytes = linux::read_bounded(&selected, 2 * 1024 * 1024)?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err(store::error("screenshot exceeds its size limit"));
    }
    store_image(locations, root, &bytes, "manual_screenshot")
}

fn store_image(locations: &Locations, root: &str, bytes: &[u8], source: &str) -> io::Result<()> {
    if !vault::unlocked(locations) {
        return Err(store::error("capture vault is locked"));
    }
    store::root(locations, root)?.open()?;
    if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 {
        return Err(store::error("screenshot exceeds its size limit"));
    }
    let buffer = crate::worker::buffer(bytes)?;
    let cancel = || !vault::unlocked(locations);
    let deadline = Instant::now() + Duration::from_secs(15);
    let input = extract::Input {
        file: &buffer,
        deadline,
        cancelled: &cancel,
    };
    let preview = input
        .decode(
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
                "scale=1080:1080:force_original_aspect_ratio=decrease",
                "-frames:v",
                "1",
                "-threads",
                "1",
                "-f",
                "image2pipe",
                "-c:v",
                "png",
                "pipe:1",
            ],
            None,
            2 * 1024 * 1024,
        )
        .map_err(|_| store::error("restricted screenshot decoding unavailable"))?;
    let mut found = extract::Extraction::default();
    extract::ocr(
        &input,
        &preview,
        &locations.data,
        extract::Anchor::default(),
        &mut found,
    )
    .map_err(|_| store::error("restricted screenshot OCR unavailable"))?;
    let text = found
        .chunks
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");
    let body = redact(locations, text.as_bytes());
    let id = catalog::random_id()?;
    vault::record(
        locations,
        vault::Capture {
            id: &id,
            root,
            kind: "screenshot",
            cwd: ".",
            source,
            text: &body[..body.floor_char_boundary(vault::TEXT_LIMIT)],
            image: &preview,
        },
    )?;
    store::print(&id)
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let values = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid capture argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    match values.as_slice() {
        ["import-frame", root] => {
            let mut bytes = Vec::new();
            io::stdin().take(2 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            store_image(locations,root,&bytes,"portal_window")
        }
        ["import-screenshot", root, image] => import_image(locations, root, image),
        [action @ ("pause" | "resume" | "stop"), id] if store::id(id) => {
            let state = path(locations, id);
            let previous = fs::read_to_string(&state)?;
            if previous == "stopped" { return Err(store::error("capture has stopped")); }
            let current = match *action {
                "pause" => "paused",
                "resume" => "active",
                _ => "stopped",
            };
            fs::write(state, current)?;
            store::print(&serde_json::json!({"run":id,"capture":current}))
        }
        _ => Err(store::error("usage: devatlas capture pause|resume|stop RUN_ID | import-screenshot ROOT_ID ABSOLUTE_IMAGE")),
    }
}

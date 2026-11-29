use super::store;
use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub(super) struct Output {
    pub status: ExitStatus,
    pub bytes: Vec<u8>,
}

pub(super) fn bounded(command: &mut Command, seconds: u64, limit: usize) -> io::Result<Output> {
    exchange(command, seconds, limit, None)
}

pub(super) fn exchange(
    command: &mut Command,
    seconds: u64,
    limit: usize,
    input: Option<Vec<u8>>,
) -> io::Result<Output> {
    let mut child = command
        .process_group(0)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let writer = input.map(|input| {
        let mut stdin = child.stdin.take().unwrap();
        std::thread::spawn(move || stdin.write_all(&input))
    });
    let mut stdout = child.stdout.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let result = (|| {
        if unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut bytes = Vec::new();
        let mut buf = [0; 8192];
        let mut eof = false;
        while Instant::now() < deadline {
            match stdout.read(&mut buf) {
                Ok(0) => eof = true,
                Ok(count) if bytes.len() + count <= limit => bytes.extend_from_slice(&buf[..count]),
                Ok(_) => return Err(store::error("adapter output exceeds its limit")),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(err) => return Err(err),
            }
            if eof {
                if let Some(status) = child.try_wait()? {
                    return Ok(Output { status, bytes });
                }
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        Err(io::ErrorKind::TimedOut.into())
    })();
    if result.is_err() {
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.wait();
    }
    if let Some(writer) = writer {
        let written = writer
            .join()
            .map_err(|_| store::error("adapter input was interrupted"))?;
        if result.as_ref().is_ok_and(|output| output.status.success()) {
            written?;
        }
    }
    result
}

pub(super) fn program(path: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    #[cfg(feature = "pipe-tests")]
    if let Some(staging) = std::env::var_os("DEVATLAS_TEST_TOOL_DIR") {
        if let Some(name) = path.file_name() {
            let staged = std::path::PathBuf::from(staging).join(name);
            if staged.is_absolute() && staged.is_file() {
                return staged;
            }
        }
    }
    path.to_owned()
}

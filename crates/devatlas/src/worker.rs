//! Restricted decoder subprocesses. Decoders see only their input stream and
//! the system runtime. Writable scratch has a zero-byte budget.
use std::{
    ffi::{c_char, CString},
    fs::File,
    io::{self, Read, Seek, Write},
    os::{
        fd::FromRawFd,
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn atlas_landlock_abi() -> i32;
    fn atlas_restrict_worker(
        program: *const c_char,
        scope: *const c_char,
        assets: *const c_char,
    ) -> i32;
    fn memfd_create(name: *const c_char, flags: u32) -> i32;
    fn kill(pid: i32, signal: i32) -> i32;
}

#[derive(Debug)]
pub(crate) enum Error {
    Unavailable,
    IsolationUnavailable,
    Cancelled,
    Deadline,
    OutputLimit,
    Decode,
}

pub(crate) fn sandbox_abi() -> i32 {
    // The query has no side effects.
    unsafe { atlas_landlock_abi() }
}

pub(crate) fn buffer(bytes: &[u8]) -> io::Result<File> {
    let fd = unsafe { memfd_create(c"devatlas-decoder-input".as_ptr(), 1) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    file.rewind()?;
    Ok(file)
}

pub(crate) fn run(
    executable: &'static str,
    args: &[&str],
    input: File,
    limit: usize,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<u8>, Error> {
    run_scoped(
        Path::new(executable),
        args.iter().map(std::ffi::OsStr::new),
        input,
        limit,
        timeout,
        cancelled,
        [None, None],
    )
}

pub(crate) fn run_scoped<'a>(
    executable: &Path,
    args: impl IntoIterator<Item = &'a std::ffi::OsStr>,
    input: File,
    limit: usize,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
    scopes: [Option<&Path>; 2],
) -> Result<Vec<u8>, Error> {
    if cancelled() {
        return Err(Error::Cancelled);
    }
    if !executable.is_file() {
        return Err(Error::Unavailable);
    }
    if sandbox_abi() < 3 {
        return Err(Error::IsolationUnavailable);
    }
    let to_cstr =
        |path: &Path| CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::Unavailable);
    let executable_c = to_cstr(executable)?;
    let [scope, assets] = scopes.map(|path| path.map(to_cstr).transpose());
    let (scope, assets) = (scope?, assets?);
    let mut command = Command::new(executable);
    command
        .args(args)
        .env_clear()
        .env("LC_ALL", "C.UTF-8")
        .env("OMP_THREAD_LIMIT", "2")
        .env("OMP_NUM_THREADS", "2")
        .env("OPENBLAS_NUM_THREADS", "1")
        .current_dir("/")
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // The C hook uses only syscalls and fixed paths. It runs after the process
    // group and pipes have been installed and before the decoder is executed.
    unsafe {
        command.pre_exec(move || {
            if atlas_restrict_worker(
                executable_c.as_ptr(),
                scope.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                assets.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            ) == 0
            {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
    let mut child = command.spawn().map_err(|_| Error::IsolationUnavailable)?;
    let pipe = child.stdout.take().expect("piped decoder output");
    let (send, recv) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        let result = match pipe.take((limit + 1) as u64).read_to_end(&mut output) {
            Ok(n) if n > limit => Err(Error::OutputLimit),
            Ok(_) => Ok(output),
            Err(_) => Err(Error::Decode),
        };
        let _ = send.send(result);
    });

    let deadline = Instant::now() + timeout;
    let mut reaped = false;
    let result = (|| {
        let mut output = None;
        loop {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(Error::Deadline);
            }
            if output.is_none() {
                match recv.recv_timeout(Duration::from_millis(15)) {
                    Ok(result) => output = Some(result?),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Decode),
                }
            }
            // Delay reaping until the output pipe has closed. While waiting,
            // the leader's PID cannot be recycled into another process group.
            match child.try_wait().map_err(|_| Error::Decode)? {
                Some(status) => {
                    reaped = true;
                    return if status.success() {
                        Ok(output.unwrap_or_default())
                    } else {
                        Err(Error::Decode)
                    };
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
    })();
    if result.is_err() {
        // Do not signal a PID after it has been reaped.
        if !reaped {
            unsafe { kill(-(child.id() as i32), 9) };
        }
        let _ = child.wait();
    }
    let _ = reader.join();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_sandboxed_decoder() {
        let available = sandbox_abi() >= 3;
        let decode = |limit| {
            run(
                "/usr/bin/printf",
                &["hello"],
                File::open("/dev/null").unwrap(),
                limit,
                Duration::from_secs(1),
                || false,
            )
        };
        if available {
            assert_eq!(decode(5).unwrap(), b"hello");
            assert!(matches!(decode(4), Err(Error::OutputLimit)));
        } else {
            assert!(matches!(decode(5), Err(Error::IsolationUnavailable)));
        }
    }
}

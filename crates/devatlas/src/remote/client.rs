use super::{root_id, TimedIo, MAX_RESULTS};
use crate::{
    catalog,
    ipc::{self, Locations, Request, Response},
    linux,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_HOSTS: usize = 8;
const FILE_LIMIT: u64 = 8192;
const PIN_ENV: &str = "DEVATLAS_SSH_HOST_PIN";
const SSH_CONFIG_ENV: &str = "DEVATLAS_SSH_CONFIG";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Enrollment {
    alias: String,
    root: String,
    fingerprint: String,
    generation: String,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn valid_alias(alias: &str) -> bool {
    (1..=63).contains(&alias.len())
        && alias.as_bytes()[0].is_ascii_lowercase()
        && alias
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

fn pin_path(locations: &Locations, alias: &str) -> io::Result<PathBuf> {
    if !valid_alias(alias) {
        return Err(invalid("enter a lowercase SSH host alias"));
    }
    Ok(locations.config.join(format!("remote-host-{alias}")))
}

fn small_file(mut file: File) -> io::Result<String> {
    let mut output = String::new();
    Read::by_ref(&mut file)
        .take(FILE_LIMIT + 1)
        .read_to_string(&mut output)?;
    if output.len() as u64 > FILE_LIMIT {
        return Err(invalid("SSH enrollment file exceeds size limit"));
    }
    Ok(output)
}

fn get(locations: &Locations, alias: &str) -> io::Result<Enrollment> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(pin_path(locations, alias)?)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != linux::uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid("invalid private SSH enrollment"));
    }
    let text = small_file(file)?;
    let mut lines = text.lines();
    let enrollment: Enrollment = serde_json::from_str(
        lines
            .next()
            .and_then(|line| line.strip_prefix("# "))
            .ok_or_else(|| invalid("invalid SSH enrollment metadata"))?,
    )?;
    if enrollment.alias != alias
        || !root_id(&enrollment.root)
        || !root_id(&enrollment.generation)
        || lines
            .next()
            .is_none_or(|line| !line.starts_with(&format!("atlas-{} ", enrollment.generation)))
        || lines.next().is_some()
    {
        return Err(invalid("invalid SSH enrollment metadata"));
    }
    Ok(enrollment)
}

fn list(locations: &Locations) -> io::Result<Vec<Enrollment>> {
    let mut result = Vec::new();
    for entry in fs::read_dir(&locations.config)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(alias) = name
            .to_str()
            .and_then(|name| name.strip_prefix("remote-host-"))
        {
            result.push(get(locations, alias)?);
            if result.len() > MAX_HOSTS {
                return Err(invalid("too many enrolled SSH hosts"));
            }
        }
    }
    result.sort_by(|left, right| left.alias.cmp(&right.alias));
    Ok(result)
}

fn pinned_key(path: &Path, expected: &str) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("a single SSH host public-key file is required"));
    }
    let text = small_file(file)?;
    let mut parts = text.split_ascii_whitespace();
    let Some(
        kind @ ("ssh-ed25519"
        | "ssh-rsa"
        | "ecdsa-sha2-nistp256"
        | "ecdsa-sha2-nistp384"
        | "ecdsa-sha2-nistp521"),
    ) = parts.next()
    else {
        return Err(invalid("unsupported SSH host public key"));
    };
    let data = parts
        .next()
        .filter(|data| {
            data.len() <= 4096
                && !data.is_empty()
                && data
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+/=".contains(&byte))
        })
        .ok_or_else(|| invalid("invalid SSH host public key"))?;
    if text.lines().count() != 1 {
        return Err(invalid("a single SSH host public-key line is required"));
    }
    let key = format!("{kind} {data}");
    let mut command = Command::new("/usr/bin/ssh-keygen")
        .args(["-l", "-E", "sha256", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    writeln!(command.stdin.take().expect("piped stdin"), "{key}")?;
    let report = command.wait_with_output()?;
    let actual = std::str::from_utf8(&report.stdout)
        .unwrap_or_default()
        .split_ascii_whitespace()
        .nth(1);
    if !report.status.success() || !expected.starts_with("SHA256:") || actual != Some(expected) {
        return Err(invalid(
            "host key does not match the independently verified SHA256 fingerprint",
        ));
    }
    Ok(key)
}

fn enroll(
    locations: &Locations,
    alias: &str,
    root: &str,
    key: &Path,
    fingerprint: &str,
) -> io::Result<Enrollment> {
    let pin = pin_path(locations, alias)?;
    if !root_id(root) {
        return Err(invalid("invalid remote root ID"));
    }
    let key = pinned_key(key, fingerprint)?;
    // Serialize the capacity check and publication across CLI processes.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(locations.config.join("ssh-enrollment.lock"))?;
    use std::os::fd::AsRawFd;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if list(locations)?.len() >= MAX_HOSTS {
        return Err(invalid("at most eight SSH hosts can be enrolled"));
    }
    let enrollment = Enrollment {
        alias: alias.into(),
        root: root.into(),
        fingerprint: fingerprint.into(),
        generation: catalog::random_id()?,
    };
    let staging = locations
        .config
        .join(format!(".ssh-enroll-{}", enrollment.generation));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staging)?;
    let result = (|| -> io::Result<()> {
        writeln!(file, "# {}", serde_json::to_string(&enrollment)?)?;
        writeln!(file, "atlas-{} {key}", enrollment.generation)?;
        file.sync_all()?;
        fs::hard_link(&staging, &pin)?;
        File::open(&locations.config)?.sync_all()
    })();
    fs::remove_file(staging)?;
    result?;
    Ok(enrollment)
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            // This invocation owns the process group, including SSH proxy helpers.
            unsafe { libc::kill(-(self.0.id() as libc::pid_t), libc::SIGKILL) };
            let _ = self.0.wait();
        }
    }
}

fn exchange(
    locations: &Locations,
    host: &Enrollment,
    mut request: Request,
    until: Instant,
) -> io::Result<Response> {
    let mut command = Command::new("/usr/bin/ssh");
    if let Some(config) = std::env::var_os(SSH_CONFIG_ENV) {
        if !Path::new(&config).is_absolute() {
            return Err(invalid("DEVATLAS_SSH_CONFIG must be an absolute path"));
        }
        command.arg("-F").arg(config);
    }
    command
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "PreferredAuthentications=publickey",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "GlobalKnownHostsFile=none",
            "-o",
            "KnownHostsCommand=none",
            "-o",
            "UpdateHostKeys=no",
            "-o",
            "VerifyHostKeyDNS=no",
            "-o",
            "CheckHostIP=no",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ConnectionAttempts=1",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
            "-o",
            "PermitLocalCommand=no",
            "-o",
            "RemoteCommand=none",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "ControlPersist=no",
            "-o",
            "SessionType=default",
            "-o",
            "ForkAfterAuthentication=no",
            "-o",
            "LogLevel=ERROR",
            "-o",
            "UserKnownHostsFile=${DEVATLAS_SSH_HOST_PIN}",
        ])
        .arg("-o")
        .arg(format!("HostKeyAlias=atlas-{}", host.generation))
        .env(PIN_ENV, pin_path(locations, &host.alias)?)
        .arg(&host.alias)
        .args(["/usr/bin/devatlas-remote", "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut ssh = Process(command.spawn()?);
    let mut tx = TimedIo::new(ssh.0.stdin.take().expect("piped stdin"), until)?;
    let mut rx = TimedIo::new(ssh.0.stdout.take().expect("piped stdout"), until)?;
    let hello = Request {
        major: ipc::MAJOR,
        minor: ipc::MINOR,
        id: 1,
        op: ipc::REMOTE_HELLO,
        ..Request::default()
    };
    ipc::write_message(&mut tx, &hello)?;
    let negotiated: Response = match ipc::read_message(&mut rx) {
        Ok(response) => response,
        Err(error) if error.kind() == io::ErrorKind::TimedOut => return Err(error),
        Err(_) => {
            let mut stderr = TimedIo::new(ssh.0.stderr.take().expect("piped stderr"), until)?;
            let mut diagnostic = Vec::new();
            let _ = stderr.by_ref().take(4096).read_to_end(&mut diagnostic);
            let diagnostic = String::from_utf8_lossy(&diagnostic);
            let message = if diagnostic.contains("Host key verification failed")
                || diagnostic.contains("HOST IDENTIFICATION HAS CHANGED")
            {
                "SSH host key verification failed"
            } else if diagnostic.contains("Permission denied") {
                "SSH authentication failed"
            } else {
                "SSH transport or host configuration unavailable"
            };
            return Err(io::Error::other(message));
        }
    };
    let capability = match request.op {
        ipc::STATUS => 1,
        ipc::SEARCH => 2,
        ipc::HIT | ipc::RESOLVE => 4,
        _ => return Err(invalid("unsupported remote operation")),
    };
    if negotiated.id != hello.id
        || negotiated.major != ipc::MAJOR
        || negotiated.minor > ipc::MINOR
        || !negotiated.error.is_empty()
        || negotiated.capabilities & capability == 0
        || negotiated.limit == 0
        || negotiated.limit > MAX_RESULTS
    {
        return Err(io::Error::other(
            "unsupported remote protocol or capability",
        ));
    }
    request.major = ipc::MAJOR;
    request.minor = negotiated.minor;
    request.id = 2;
    request.root = host.root.clone();
    if request.limit > negotiated.limit {
        request.limit = negotiated.limit;
    }
    ipc::write_message(&mut tx, &request)?;
    drop(tx);
    let response: Response = ipc::read_message(&mut rx)?;
    if response.major != ipc::MAJOR || response.minor > ipc::MINOR || response.id != request.id {
        return Err(io::Error::other("invalid remote response"));
    }
    loop {
        if let Some(exit) = ssh.0.try_wait()? {
            if !exit.success() {
                return Err(io::Error::other("SSH session ended with an error"));
            }
            break;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(left.min(Duration::from_millis(10)));
    }
    if get(locations, &host.alias).as_ref().ok() != Some(host) {
        return Err(io::Error::other("SSH host enrollment was revoked"));
    }
    if !response.error.is_empty() {
        return Err(io::Error::other(match response.error.as_str() {
            "permission_denied" => "remote root was not shared or is no longer available",
            "unsupported" => "operation is unavailable for remote search",
            "stale_revision" => "remote result is no longer available",
            "deadline_exceeded" => "remote search exceeded its deadline",
            _ => "remote index could not fulfill the request",
        }));
    }
    Ok(response)
}

fn status(locations: &Locations, enrollment: &Enrollment) -> io::Result<serde_json::Value> {
    let start = Instant::now();
    let request = Request {
        op: ipc::STATUS,
        ..Request::default()
    };
    let reply = exchange(locations, enrollment, request, start + CONNECT_TIMEOUT)?;
    let [root] = reply.roots.as_slice() else {
        return Err(io::Error::other(
            "remote response did not contain the approved root",
        ));
    };
    if root.id != enrollment.root {
        return Err(io::Error::other(
            "remote response contains an unapproved root",
        ));
    }
    Ok(
        serde_json::json!({"host": enrollment, "coverage": root.coverage, "workspace": root.workspace,
        "job": root.job, "latency_ms": start.elapsed().as_millis()}),
    )
}

pub fn command(args: Vec<OsString>) -> io::Result<()> {
    let locations = Locations::from_env()?;
    locations.prepare()?;
    let args = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| invalid("invalid remote command argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let output = match args.as_slice() {
        ["enroll", alias, root, key, fingerprint] => serde_json::to_value(enroll(&locations, alias, root, Path::new(key), fingerprint)?)?,
        ["list"] => serde_json::to_value(list(&locations)?)?,
        ["status", alias] => status(&locations, &get(&locations, alias)?)?,
        ["revoke", alias] => {
            fs::remove_file(pin_path(&locations, alias)?)?;
            File::open(&locations.config)?.sync_all()?;
            serde_json::json!({"revoked": alias})
        }
        _ => return Err(invalid("usage: devatlas remote enroll ALIAS ROOT_ID HOST_PUBLIC_KEY SHA256:FINGERPRINT | list | status ALIAS | revoke ALIAS")),
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

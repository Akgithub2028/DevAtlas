use super::{root_id, TimedIo, MAX_RESULTS};
use crate::{
    catalog,
    ipc::{self, Hit, Locations, Message, Request, Response},
    linux,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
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
    let parent = std::process::id() as libc::pid_t;
    // A cancelled desktop request terminates the CLI process. Ensure its SSH
    // child also exits if the CLI cannot run its normal cleanup.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::EINTR));
            }
            Ok(())
        });
    }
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

#[derive(Serialize)]
pub struct Coverage {
    pub host: String,
    pub state: &'static str,
    pub latency_ms: u128,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    query: String,
    sources: BTreeMap<String, String>,
}

fn remote_id(id: &str) -> Option<(&str, &str, &str)> {
    let rest = id.strip_prefix("ssh:")?;
    let (alias, rest) = rest.split_once(':')?;
    let (generation, hit) = rest.split_once(':')?;
    if valid_alias(alias) && root_id(generation) && safe_hit_id(hit) {
        Some((alias, generation, hit))
    } else {
        None
    }
}

fn safe_hit_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
}

pub fn hit_host(id: &str) -> Option<&str> {
    remote_id(id).map(|(alias, _, _)| alias)
}

fn enforce_scope(host: &Enrollment, request: &Request, response: &mut Response) -> io::Result<()> {
    if !response.roots.is_empty()
        || !response.preview.is_empty()
        || response.hits.len() > MAX_RESULTS as usize
        || response.cursor.len() > 128
        || response.hits.iter().any(|hit| {
            hit.root != host.root
                || (!request.workspace.is_empty() && hit.workspace != request.workspace)
                || hit.kind == "git"
                || !safe_hit_id(&hit.id)
                || !super::safe_relative(linux::path(&hit.path))
                || hit.path.contains(&0)
                || hit.snippet.len() > super::MAX_EXCERPT_BYTES
                || hit.locations.len() > 8
                || hit
                    .locations
                    .iter()
                    .any(|loc| !loc.dependency_path.is_empty())
        })
    {
        return Err(io::Error::other(
            "remote reply exceeds the approved scope or protocol bounds",
        ));
    }
    for hit in &mut response.hits {
        hit.id = format!("ssh:{}:{}:{}", host.alias, host.generation, hit.id);
    }
    Ok(())
}

pub fn resolve(locations: &Locations, id: &str, excerpt: bool) -> io::Result<Response> {
    let Some((alias, generation, hit)) = remote_id(id) else {
        return Err(invalid("invalid remote result locator"));
    };
    let host = get(locations, alias)?;
    if host.generation != generation {
        return Err(invalid("remote result belongs to a revoked enrollment"));
    }
    let request = Request {
        op: if excerpt { ipc::HIT } else { ipc::RESOLVE },
        hit: hit.into(),
        ..Request::default()
    };
    let mut response = exchange(
        locations,
        &host,
        request.clone(),
        Instant::now() + CONNECT_TIMEOUT,
    )?;
    enforce_scope(&host, &request, &mut response)?;
    if response.hits.len() != 1 || response.hits[0].id != id {
        return Err(io::Error::other("remote result is no longer available"));
    }
    Ok(response)
}

pub fn federated(
    locations: &Locations,
    mut request: Request,
    cursor: &str,
) -> io::Result<(Response, Vec<Coverage>)> {
    if request.op != ipc::SEARCH || request.shell_only || !request.root.is_empty() {
        return Err(invalid(
            "remote search requires an explicit search across roots",
        ));
    }
    if cursor.len() > 4096 {
        return Err(invalid("invalid federated search cursor"));
    }
    let hosts = list(locations).or_else(|error| match error.kind() {
        io::ErrorKind::NotFound if !locations.config.exists() => Ok(Vec::new()),
        _ => Err(error),
    })?;
    let key_request = Request {
        id: 0,
        deadline_ms: 0,
        ..request.clone()
    };
    let query = blake3::hash(&key_request.encode()).to_hex().to_string();
    if request.limit == 0 {
        request.limit = MAX_RESULTS;
    }
    let sources = if cursor.is_empty() {
        std::iter::once(("local".to_owned(), String::new()))
            .chain(
                hosts
                    .iter()
                    .map(|host| (host.generation.clone(), String::new())),
            )
            .collect()
    } else {
        let previous: Cursor =
            serde_json::from_str(cursor).map_err(|_| invalid("invalid federated search cursor"))?;
        if previous.query != query
            || previous.sources.is_empty()
            || previous.sources.len() > MAX_HOSTS + 1
            || previous
                .sources
                .iter()
                .any(|(key, value)| (key != "local" && !root_id(key)) || value.len() > 128)
        {
            return Err(invalid("federated search cursor does not match the query"));
        }
        previous.sources
    };
    let local_time = Duration::from_millis(if request.deadline_ms == 0 {
        3000
    } else {
        request.deadline_ms
    });
    let remote_time = local_time.min(CONNECT_TIMEOUT);
    let start = Instant::now();
    let mut pages = VecDeque::new();
    let mut coverage = Vec::new();
    let mut pending = BTreeMap::new();
    thread::scope(|scope| {
        let mut tasks = Vec::new();
        if let Some(cursor) = sources.get("local") {
            let local = Request {
                cursor: cursor.clone(),
                ..request.clone()
            };
            tasks.push((
                "local",
                "local",
                scope.spawn(move || {
                    let response = ipc::call_socket(
                        &locations.socket(),
                        &local,
                        local_time + Duration::from_millis(500),
                    )?;
                    if !response.error.is_empty() {
                        return Err(io::Error::other(response.error));
                    }
                    Ok((response, start.elapsed()))
                }),
            ));
        }
        for host in &hosts {
            let Some(cursor) = sources.get(&host.generation) else {
                continue;
            };
            let remote = Request {
                cursor: cursor.clone(),
                deadline_ms: remote_time.as_millis() as u64,
                path: Vec::new(),
                ..request.clone()
            };
            tasks.push((
                &host.alias,
                &host.generation,
                scope.spawn(move || {
                    if remote.mode > ipc::REGEX {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "search mode is unavailable over SSH",
                        ));
                    }
                    let mut reply = exchange(locations, host, remote.clone(), start + remote_time)?;
                    enforce_scope(host, &remote, &mut reply)?;
                    Ok((reply, start.elapsed()))
                }),
            ));
        }
        if tasks.len() != sources.len() {
            coverage.push(Coverage {
                host: "remote".into(),
                state: "unavailable",
                latency_ms: 0,
                error: Some("an SSH host enrollment changed during pagination".into()),
            });
        }
        for (label, source, task) in tasks {
            let result = task
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("search worker failed")));
            match result {
                Ok((reply, duration)) => {
                    let state = if reply.partial { "partial" } else { "searched" };
                    coverage.push(Coverage {
                        host: label.into(),
                        state,
                        latency_ms: duration.as_millis(),
                        error: None,
                    });
                    if !reply.cursor.is_empty() {
                        pending.insert(source.into(), reply.cursor);
                    }
                    pages.push_back(VecDeque::from(reply.hits));
                }
                Err(error) => {
                    let state = match error.kind() {
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timeout",
                        io::ErrorKind::Unsupported => "unsupported",
                        _ => "unavailable",
                    };
                    coverage.push(Coverage {
                        host: label.into(),
                        state,
                        latency_ms: start.elapsed().as_millis(),
                        error: Some(error.to_string()),
                    });
                }
            }
        }
    });
    let mut ids = HashSet::new();
    let mut hits: Vec<Hit> = Vec::new();
    while let Some(mut page) = pages.pop_front() {
        if let Some(hit) = page.pop_front() {
            if ids.insert(hit.id.clone()) {
                hits.push(hit);
            }
        }
        if !page.is_empty() {
            pages.push_back(page);
        }
    }
    let cursor = if pending.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&Cursor {
            query,
            sources: pending,
        })?
    };
    let partial = coverage.iter().any(|item| item.state != "searched");
    Ok((
        Response {
            major: ipc::MAJOR,
            minor: ipc::MINOR,
            id: request.id,
            hits,
            cursor,
            partial,
            ..Response::default()
        },
        coverage,
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_out_of_scope_responses_before_merge() {
        let enrolled = Enrollment {
            alias: "fixture".into(),
            root: "ab".repeat(16),
            fingerprint: "fixture".into(),
            generation: "cd".repeat(16),
        };
        let request = Request {
            workspace: "shared".into(),
            ..Request::default()
        };
        let hit = Hit {
            id: "1.2.0-0".into(),
            root: enrolled.root.clone(),
            workspace: request.workspace.clone(),
            path: b"src/main.rs".to_vec(),
            ..Hit::default()
        };
        let reply = |hit| Response {
            hits: vec![hit],
            ..Response::default()
        };
        for path in [b"/etc/passwd".as_slice(), b"../outside", b"bad\0path"] {
            assert!(enforce_scope(
                &enrolled,
                &request,
                &mut reply(Hit {
                    path: path.to_vec(),
                    ..hit.clone()
                })
            )
            .is_err());
        }
        assert!(enforce_scope(
            &enrolled,
            &request,
            &mut reply(Hit {
                root: "ef".repeat(16),
                ..hit.clone()
            })
        )
        .is_err());
        assert!(enforce_scope(
            &enrolled,
            &request,
            &mut reply(Hit {
                workspace: "other".into(),
                ..hit.clone()
            })
        )
        .is_err());
        let mut scoped = reply(hit);
        enforce_scope(&enrolled, &request, &mut scoped).unwrap();
        assert_eq!(hit_host(&scoped.hits[0].id), Some("fixture"));
    }
}

use devatlas::{
    ipc::{self, Locations, Request, Response},
    linux,
};
use std::{
    env,
    ffi::OsString,
    fmt::Write as _,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    time::{Duration, Instant},
};

const USAGE: &str = "DevAtlas local search

devatlas doctor [--json]
devatlas status [--workspace NAME] [--json]
devatlas roots add [--workspace NAME] [--poll] DIR
devatlas roots list [--workspace NAME] [--json]
devatlas roots remove ROOT_ID
devatlas scan [--workspace NAME] [--root ID] [--wait]
devatlas search [--workspace NAME] [--root ID] [--literal|--regex] [--case fold|sensitive]
                [--limit N] [--cursor TOKEN] [--json] QUERY
devatlas hit [--workspace NAME] HIT_ID
devatlas resolve [--workspace NAME] HIT_ID
devatlas cancel REQUEST_ID
devatlas daemon start|stop|status

Use devatlasd --foreground when running without systemd.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("devatlas: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args_os().skip(1).peekable();
    let mut json = false;
    if args.peek().is_some_and(|arg| arg == "--json") {
        let _ = args.next();
        json = true;
    }
    let Some(verb) = args.next() else {
        println!("{USAGE}");
        return Ok(());
    };
    if verb == "--help" || verb == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    if verb == "--version" {
        println!("devatlas {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if verb == "daemon" {
        let action = args.next().ok_or("expected daemon start, stop or status")?;
        if args.next().is_some() || !["start", "stop", "status"].iter().any(|cmd| &action == cmd) {
            return Err("expected daemon start, stop or status".into());
        }
        let status = Command::new("systemctl")
            .arg("--user")
            .arg(action)
            .arg("devatlas.service")
            .status()
            .map_err(|err| err.to_string())?;
        return status
            .success()
            .then_some(())
            .ok_or("systemd user service command failed".into());
    }
    let mut request = Request {
        major: ipc::MAJOR,
        minor: ipc::MINOR,
        id: id(),
        ..Request::default()
    };
    let doctor = verb == "doctor";
    request.op = match verb.to_str() {
        Some("status" | "doctor") => ipc::STATUS,
        Some("roots") => match args.next().as_deref().and_then(|s| s.to_str()) {
            Some("add") => ipc::ADD_ROOT,
            Some("list") => ipc::LIST_ROOTS,
            Some("remove") => ipc::REMOVE_ROOT,
            _ => return Err("expected roots add, list or remove".into()),
        },
        Some("scan") => ipc::SCAN,
        Some("search") => ipc::SEARCH,
        Some("hit") => ipc::HIT,
        Some("resolve") => ipc::RESOLVE,
        Some("cancel") => ipc::CANCEL,
        _ => return Err("unknown command, use --help".into()),
    };
    let mut positional = Vec::new();
    let mut flags = true;
    let mut wait = false;
    while let Some(arg) = args.next() {
        if !flags {
            positional.push(arg);
            continue;
        }
        let mut next = || {
            args.next()
                .ok_or_else(|| format!("missing value for {}", arg.to_string_lossy()))
                .and_then(|s| {
                    s.into_string()
                        .map_err(|_| "option value must be UTF-8".into())
                })
        };
        match arg.to_str() {
            Some("--") => flags = false,
            Some("--json") => json = true,
            Some("--workspace") => request.workspace = next()?,
            Some("--root")
                if matches!(
                    request.op,
                    ipc::SCAN | ipc::SEARCH | ipc::HIT | ipc::RESOLVE
                ) =>
            {
                request.root = next()?
            }
            Some("--poll") if request.op == ipc::ADD_ROOT => request.poll = true,
            Some("--wait") if request.op == ipc::SCAN => wait = true,
            Some("--literal" | "--regex") if request.op == ipc::SEARCH => {
                if request.mode != ipc::LEXICAL {
                    return Err("choose one search mode".into());
                }
                request.mode = if arg == "--literal" {
                    ipc::LITERAL
                } else {
                    ipc::REGEX
                };
            }
            Some("--case") if request.op == ipc::SEARCH => {
                request.fold = match next()?.as_str() {
                    "fold" => true,
                    "sensitive" => false,
                    _ => return Err("choose fold or sensitive".into()),
                }
            }
            Some("--limit") if request.op == ipc::SEARCH => {
                request.limit = integer(&next()?, 1, 100)?
            }
            Some("--cursor") if request.op == ipc::SEARCH => request.cursor = next()?,
            Some("--deadline-ms") => request.deadline_ms = integer(&next()?, 1, 30_000)?,
            Some("--request-id") => request.id = integer(&next()?, 1, u64::MAX)?,
            Some(other) if other.starts_with('-') => {
                return Err(format!("unknown option {other:?}"))
            }
            _ => positional.push(arg),
        }
    }
    match request.op {
        ipc::ADD_ROOT => {
            let path = PathBuf::from(one(&positional)?);
            let path = if path.is_absolute() {
                path
            } else {
                env::current_dir()
                    .map_err(|err| err.to_string())?
                    .join(path)
            };
            request.path = path.as_os_str().as_bytes().to_vec();
            if request.workspace.is_empty() {
                request.workspace = "default".into();
            }
        }
        ipc::REMOVE_ROOT => {
            request.root = one(&positional)?.to_str().ok_or("invalid root ID")?.into()
        }
        ipc::HIT | ipc::RESOLVE | ipc::CANCEL => {
            request.hit = one(&positional)?
                .to_str()
                .ok_or("invalid identifier")?
                .into()
        }
        ipc::SEARCH => {
            request.query = positional
                .iter()
                .map(|s| s.to_str().ok_or("query must be UTF-8"))
                .collect::<Result<Vec<_>, _>>()?
                .join(" ")
        }
        _ if !positional.is_empty() => return Err("unexpected positional arguments".into()),
        _ => {}
    }
    request
        .validate()
        .map_err(|_| "request fields exceed protocol limits")?;
    let locations = Locations::from_env().map_err(|err| err.to_string())?;
    let socket = locations.socket();
    let mut response = match ipc::call(&socket, &request) {
        Ok(response) => checked(response)?,
        Err(err) if doctor => {
            if json {
                println!(
                    "{{\"daemon\":false,\"backend\":\"tantivy\",\"socket\":{}}}",
                    quote(&socket.to_string_lossy())
                );
            }
            return Err(format!("local daemon unavailable ({})", err.kind()));
        }
        Err(err) => {
            return Err(format!(
                "local daemon unavailable ({}). Start devatlasd --foreground or the user service",
                err.kind()
            ))
        }
    };
    let mut op = request.op;
    if wait {
        let scopes: Vec<_> = response.roots.iter().map(|root| root.id.clone()).collect();
        response = wait_for_scan(&socket, &request.workspace, &scopes)?;
        op = ipc::STATUS;
    }
    if doctor && !json {
        println!(
            "DevAtlas daemon online · protocol {}.{} · Tantivy",
            response.major, response.minor
        );
    }
    print_response(&response, op, json);
    Ok(())
}

fn one(values: &[OsString]) -> Result<&OsString, String> {
    if let [arg] = values {
        Ok(arg)
    } else {
        Err("expected exactly one argument".into())
    }
}

fn integer(value: &str, min: u64, max: u64) -> Result<u64, String> {
    value
        .parse()
        .ok()
        .filter(|n| (*n >= min) && (*n <= max))
        .ok_or_else(|| format!("expected integer in {min}..={max}"))
}

fn id() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    ((nanos as u64) ^ (u64::from(std::process::id()) << 33)).max(1)
}

fn checked(response: Response) -> Result<Response, String> {
    if response.error.is_empty() {
        Ok(response)
    } else {
        Err(format!("{}: {}", response.error, response.message))
    }
}

fn wait_for_scan(socket: &Path, workspace: &str, scopes: &[String]) -> Result<Response, String> {
    let started = Instant::now();
    let mut request = Request {
        op: ipc::LIST_ROOTS,
        major: ipc::MAJOR,
        workspace: workspace.into(),
        ..Request::default()
    };
    while started.elapsed() < Duration::from_secs(300) {
        request.id = id();
        let response = checked(ipc::call(socket, &request).map_err(|err| err.to_string())?)?;
        let mut ready = true;
        for scope in scopes {
            let root = response
                .roots
                .iter()
                .find(|r| &r.id == scope)
                .ok_or("root removed during scan")?;
            if root.job == "retryable" {
                return Err(format!("reconciliation incomplete ({})", root.coverage));
            }
            ready &= root.job == "succeeded";
        }
        if ready {
            let request = Request {
                op: ipc::STATUS,
                id: id(),
                ..request.clone()
            };
            let status = checked(ipc::call(socket, &request).map_err(|err| err.to_string())?)?;
            if status.pending == 0
                && !status.rebuilding
                && status
                    .roots
                    .iter()
                    .filter(|r| scopes.contains(&r.id))
                    .all(|r| r.job == "succeeded")
            {
                return Ok(status);
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    Err("scan did not settle within five minutes".into())
}

fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn safe(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

fn print_response(response: &Response, op: u64, json: bool) {
    if json {
        let roots: Vec<_> = response.roots.iter().map(|r| format!(
            "{{\"id\":{},\"workspace\":{},\"path\":{},\"path_bytes\":{},\"coverage\":{},\"job\":{},\"watched\":{},\"last_reconciled\":{},\"poll\":{}}}",
            quote(&r.id), quote(&r.workspace), quote(&String::from_utf8_lossy(&r.path)),
            quote(&linux::hex(&r.path)), quote(&r.coverage), quote(&r.job), r.watched,r.last_reconciled,r.poll)).collect();
        let hits: Vec<_> = response.hits.iter().map(|h| format!(
            "{{\"id\":{},\"root\":{},\"workspace\":{},\"path\":{},\"path_bytes\":{},\"kind\":{},\"revision\":{},\"line\":{},\"offset\":{},\"snippet\":{},\"match_start\":{},\"match_end\":{},\"state\":{}}}",
            quote(&h.id),quote(&h.root),quote(&h.workspace),quote(&String::from_utf8_lossy(&h.path)),
            quote(&linux::hex(&h.path)),quote(&h.kind),h.revision,h.line,h.offset,quote(&h.snippet),
            h.match_start,h.match_end,quote(&h.state))).collect();
        println!(
            "{{\"daemon\":true,\"backend\":\"tantivy\",\"request_id\":{},\"roots\":[{}],\"hits\":[{}],\"cursor\":{},\"partial\":{},\"files\":{},\"content_files\":{},\"bytes\":{},\"limit\":{},\"generation\":{},\"checkpoint\":{},\"pending\":{},\"free\":{},\"watch_overflows\":{},\"extraction_pending\":{},\"rebuilding\":{},\"write_paused\":{}}}",
            response.id,roots.join(","),hits.join(","),quote(&response.cursor),response.partial,
            response.files,response.content_files,response.bytes,response.limit,response.generation,
            response.checkpoint,response.pending,response.free,response.watch_overflows,response.extraction_pending,response.rebuilding,response.write_paused);
        return;
    }
    for root in &response.roots {
        println!(
            "{}  {}  {}  {} ({}, {} watches)",
            root.id,
            safe(&root.workspace),
            safe(&String::from_utf8_lossy(&root.path)),
            root.coverage,
            root.job,
            root.watched
        );
    }
    for hit in &response.hits {
        println!(
            "{}:{}  [{}]  {}",
            safe(&String::from_utf8_lossy(&hit.path)),
            hit.line,
            hit.kind,
            hit.id
        );
        if !hit.snippet.is_empty() {
            println!("  {}", safe(&hit.snippet));
        }
    }
    if op == ipc::STATUS {
        println!(
            "{} files · {} indexed bodies · {} pending · {} / {} bytes",
            response.files,
            response.content_files,
            response.pending,
            response.bytes,
            response.limit
        );
    }
    if response.partial {
        println!("Coverage is partial. See devatlas status for root state.");
    }
    if !response.cursor.is_empty() {
        println!("Next cursor {}", response.cursor);
    }
    if op == ipc::SEARCH && response.hits.is_empty() {
        println!("0 results");
    }
    let _ = io::Write::flush(&mut io::stdout());
}

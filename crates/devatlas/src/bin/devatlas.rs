use devatlas::{
    ipc::{self, Locations, Request, Response},
    linux, remote,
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
devatlas roots add [--workspace NAME] [--poll] [--notebook-outputs] DIR
devatlas roots list [--workspace NAME] [--json]
devatlas roots remove ROOT_ID
devatlas roots shell ROOT_ID on|off
devatlas roots git-metadata ROOT_ID DIRECTORY|off
devatlas roots git-history ROOT_ID LIMIT
devatlas scan [--workspace NAME] [--root ID] [--wait]
devatlas search [--workspace NAME] [--root ID|--remote] [--literal|--regex|--semantic|--hybrid]
                [--case fold|sensitive] [--limit N] [--cursor TOKEN] [--json] QUERY
devatlas search --image-example FILE [FILTERS]
devatlas hit HIT_ID
devatlas resolve HIT_ID
devatlas preview HIT_ID
devatlas analyze-media HIT_ID --start-ms N --end-ms N
devatlas inspect PATH
devatlas lsp-import SOURCE DOCUMENT_SYMBOLS_JSON
devatlas cancel REQUEST_ID
devatlas models list
devatlas models import PACK DIRECTORY
devatlas models probe PACK TEXT
devatlas enrichment pause|resume|battery-on|battery-auto
devatlas open-search [-- QUERY]
devatlas daemon start|stop|status
devatlas data delete --yes
devatlas run --root ID [--cwd DIR] [--input FILE] [--output FILE] [--artifacts on|notebook] [--capture terminal] -- PROGRAM [ARGS]
devatlas runs ROOT_ID
devatlas artifact register input|output PATH [NOTEBOOK DIGEST CELL EXECUTION_ID]
devatlas lineage [export] ROOT_ID PATH | import ROOT_ID | path ABSOLUTE_PATH
devatlas timeline ROOT_ID [--before CURSOR]
devatlas capture pause|resume|stop RUN_ID | import-screenshot ROOT_ID IMAGE
devatlas vault unlock|lock|status|search ROOT_ID QUERY|hit ROOT_ID ID|purge ROOT_ID --yes
devatlas workspace capture|list|inspect|export|import|rename|duplicate ...
devatlas workspace attach-editor|attach-tmux|attach-compose ...
devatlas backup preview ROOT LOGICAL_ROOT [--snapshot ID] [--file RELATIVE_PATH] ...
devatlas backup seal ROOT LOGICAL_ROOT COLLECTION SNAPSHOT --approve DIGEST
devatlas backup recover ROOT LOGICAL_ROOT COLLECTION [--max-bytes N]
devatlas account configure ISSUER CLIENT_ID PORT SERVICE SCOPE
devatlas account status|sign-in|sign-out|export|delete --yes|revoke-device ID
devatlas account billing status|checkout|manage
devatlas sync device init|show | membership create|show|enroll|revoke|accept
devatlas sync seal COLLECTION OBJECT REVISION [PARENT] | open COLLECTION | recovery export|import FILE
devatlas sync outbox enqueue|list COLLECTION | deliver COLLECTION OBJECT REVISION DIRECTORY
devatlas restore plan SNAPSHOT [--fresh DIR] [--editor] [--tmux] [--compose]
devatlas restore inspect|services-ready PLAN
devatlas restore apply|rollback PLAN --approve HASH [--approve-services]
devatlas mcp serve --grant ID | grant create ROOT MINUTES EXCERPT_BYTES [--lineage] | grant list ROOT | grant revoke ID
devatlas storage review ROOT | plan ROOT KEEP MOVE... | inspect PLAN | apply|restore PLAN --approve HASH
devatlas remote enroll ALIAS ROOT_ID HOST_PUBLIC_KEY SHA256:FINGERPRINT | list | status ALIAS | revoke ALIAS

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
    if verb == "remote" {
        return devatlas::remote::command(args.collect()).map_err(|error| error.to_string());
    }
    if let Some(
        command @ ("run" | "runs" | "artifact" | "lineage" | "timeline" | "vault" | "capture"
        | "workspace" | "backup" | "account" | "sync" | "restore" | "mcp" | "storage"),
    ) = verb.to_str()
    {
        if let Some(status) =
            devatlas::community::command(command, args.collect()).map_err(|err| err.to_string())?
        {
            std::process::exit(status);
        }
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
    if verb == "data" {
        if !args.next().is_some_and(|a| a == "delete")
            || !args.next().is_some_and(|a| a == "--yes")
            || args.next().is_some()
        {
            return Err("usage: devatlas data delete --yes".into());
        }
        let locations = Locations::from_env().map_err(|err| err.to_string())?;
        return locations.delete_local_data().map_err(|err| err.to_string());
    }
    if verb == "open-search" {
        let program = env::var_os("DEVATLAS_DESKTOP")
            .unwrap_or_else(|| OsString::from("/usr/lib/devatlas/devatlas-desktop"));
        let input: Vec<_> = args.collect();
        let mut app = Command::new(program);
        if input.len() >= 2 && input[0] == "--" {
            app.arg("--query")
                .arg(input[1..].join(std::ffi::OsStr::new(" ")));
        } else if !input.is_empty() {
            app.args(input);
        }
        return app
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("native app unavailable ({})", e.kind()));
    }
    if verb == "models" {
        let locations = Locations::from_env().map_err(|err| err.to_string())?;
        match args.next().as_deref().and_then(|a| a.to_str()) {
            Some("list") if args.next().is_none() => {}
            Some("probe") => {
                let name = args
                    .next()
                    .and_then(|a| a.into_string().ok())
                    .ok_or("expected pack name")?;
                let text = args
                    .next()
                    .and_then(|a| a.into_string().ok())
                    .ok_or("expected probe text")?;
                if args.next().is_some() {
                    return Err("unexpected probe arguments".into());
                }
                println!(
                    "{}",
                    devatlas::packs::probe(&locations.data, &name, &text)
                        .map_err(|e| e.to_string())?
                );
                return Ok(());
            }
            Some("import") => {
                let name = args
                    .next()
                    .and_then(|a| a.into_string().ok())
                    .ok_or("expected pack name")?;
                let source = args
                    .next()
                    .map(PathBuf::from)
                    .ok_or("expected directory with pinned artifacts")?;
                if args.next().is_some() {
                    return Err("unexpected model arguments".into());
                }
                locations.prepare().map_err(|err| err.to_string())?;
                let source = std::path::absolute(source).map_err(|err| err.to_string())?;
                devatlas::packs::install(&locations.data, &name, &source)
                    .map_err(|err| err.to_string())?;
            }
            _ => {
                return Err(
                    "expected models list, models import PACK DIRECTORY or models probe PACK TEXT"
                        .into(),
                )
            }
        }
        let status = devatlas::packs::status(&locations.data);
        println!(
            "{}",
            serde_json::to_string_pretty(&status).map_err(|err| err.to_string())?
        );
        return Ok(());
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
            Some("shell") => ipc::ROOT_SHELL,
            Some("git-metadata") => ipc::ROOT_GIT,
            Some("git-history") => ipc::GIT_HISTORY,
            _ => return Err("expected roots add, list or remove".into()),
        },
        Some("scan") => ipc::SCAN,
        Some("search") => ipc::SEARCH,
        Some("hit") => ipc::HIT,
        Some("resolve") => ipc::RESOLVE,
        Some("inspect") => ipc::INSPECT,
        Some("lsp-import") => ipc::LSP_IMPORT,
        Some("preview") => ipc::PREVIEW,
        Some("analyze-media") => ipc::MEDIA_RANGE,
        Some("enrichment") => ipc::ENRICHMENT,
        Some("cancel") => ipc::CANCEL,
        _ => return Err("unknown command, use --help".into()),
    };
    let mut positional = Vec::new();
    let mut flags = true;
    let mut wait = false;
    let mut federate = false;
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
                    ipc::SCAN | ipc::SEARCH | ipc::HIT | ipc::RESOLVE | ipc::PREVIEW | ipc::INSPECT
                ) =>
            {
                request.root = next()?
            }
            Some("--poll") if request.op == ipc::ADD_ROOT => request.poll = true,
            Some("--shell-only") if matches!(request.op, ipc::SEARCH | ipc::HIT | ipc::RESOLVE) => {
                request.shell_only = true
            }
            Some("--notebook-outputs") if request.op == ipc::ADD_ROOT => {
                request.notebook_outputs = true
            }
            Some("--wait") if request.op == ipc::SCAN => wait = true,
            Some("--remote") if request.op == ipc::SEARCH => federate = true,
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
            Some("--semantic" | "--hybrid") if request.op == ipc::SEARCH => {
                if request.mode != ipc::LEXICAL {
                    return Err("choose one search mode".into());
                }
                request.mode = if arg == "--semantic" {
                    ipc::SEMANTIC
                } else {
                    ipc::HYBRID
                };
            }
            Some("--image-example") if request.op == ipc::SEARCH => {
                if request.mode != ipc::LEXICAL {
                    return Err("choose one search mode".into());
                }
                let path = args
                    .next()
                    .map(PathBuf::from)
                    .ok_or("expected an example image file")?;
                let path = std::path::absolute(path).map_err(|e| e.to_string())?;
                request.path = path.as_os_str().as_bytes().to_vec();
                request.mode = ipc::IMAGE_EXAMPLE;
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
            Some("--start-ms") if request.op == ipc::MEDIA_RANGE => {
                request.start_ms = integer(&next()?, 0, 86_400_000)?
            }
            Some("--end-ms") if request.op == ipc::MEDIA_RANGE => {
                request.end_ms = integer(&next()?, 1, 86_400_000)?
            }
            Some("--request-id") => request.id = integer(&next()?, 1, u64::MAX)?,
            Some(other) if other.starts_with('-') => {
                return Err(format!("unknown option {other:?}"))
            }
            _ => positional.push(arg),
        }
    }
    match request.op {
        ipc::LSP_IMPORT => {
            use std::io::Read;
            if positional.len() != 2 {
                return Err("expected lsp-import SOURCE DOCUMENT_SYMBOLS_JSON".into());
            }
            let source =
                std::path::absolute(Path::new(&positional[0])).map_err(|e| e.to_string())?;
            request.path = source.as_os_str().as_bytes().to_vec();
            let input = std::fs::File::open(&positional[1]).map_err(|e| e.to_string())?;
            input
                .take(128 * 1024 + 1)
                .read_to_end(&mut request.payload)
                .map_err(|e| e.to_string())?;
        }
        ipc::ADD_ROOT | ipc::INSPECT => {
            let path = PathBuf::from(one(&positional)?);
            let path = if path.is_absolute() {
                path
            } else {
                env::current_dir()
                    .map_err(|err| err.to_string())?
                    .join(path)
            };
            request.path = path.as_os_str().as_bytes().to_vec();
            if request.op == ipc::ADD_ROOT && request.workspace.is_empty() {
                request.workspace = "default".into();
            }
        }
        ipc::ROOT_GIT => {
            if positional.len() != 2 {
                return Err("expected roots git-metadata ROOT_ID DIRECTORY|off".into());
            }
            request.root = positional[0].to_str().ok_or("invalid root ID")?.into();
            if positional[1] != "off" {
                let path = std::path::absolute(Path::new(&positional[1]))
                    .map_err(|err| err.to_string())?;
                request.path = path.as_os_str().as_bytes().to_vec();
            }
        }
        ipc::ROOT_SHELL | ipc::GIT_HISTORY => {
            if positional.len() != 2 {
                return Err("expected a root ID and setting value".into());
            }
            request.root = positional[0].to_str().ok_or("invalid root ID")?.into();
            request.query = positional[1]
                .to_str()
                .ok_or("expected setting value")?
                .into();
        }
        ipc::REMOVE_ROOT => {
            request.root = one(&positional)?.to_str().ok_or("invalid root ID")?.into()
        }
        ipc::HIT | ipc::RESOLVE | ipc::PREVIEW | ipc::CANCEL | ipc::MEDIA_RANGE => {
            request.hit = one(&positional)?
                .to_str()
                .ok_or("invalid identifier")?
                .into()
        }
        ipc::ENRICHMENT => request.query = one(&positional)?.to_string_lossy().into_owned(),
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
    let locations = Locations::from_env().map_err(|err| err.to_string())?;
    if matches!(request.op, ipc::HIT | ipc::RESOLVE) && request.hit.starts_with("ssh:") {
        if request.shell_only || !request.root.is_empty() || !request.workspace.is_empty() {
            return Err("remote results can only be resolved through their enrolled scope".into());
        }
        let response = remote::resolve(&locations, &request.hit, request.op == ipc::HIT)
            .map_err(|err| err.to_string())?;
        print_response(&response, request.op, json, None);
        return Ok(());
    }
    let cursor = if federate {
        std::mem::take(&mut request.cursor)
    } else {
        String::new()
    };
    request
        .validate()
        .map_err(|_| "request fields exceed protocol limits")?;
    if federate {
        let (response, coverage) =
            remote::federated(&locations, request, &cursor).map_err(|err| err.to_string())?;
        print_response(&response, ipc::SEARCH, json, Some(&coverage));
        return Ok(());
    }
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
    print_response(&response, op, json, None);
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

fn print_response(response: &Response, op: u64, json: bool, coverage: Option<&[remote::Coverage]>) {
    if json {
        let roots: Vec<_> = response
            .roots
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id, "workspace": r.workspace, "path": String::from_utf8_lossy(&r.path),
                    "path_bytes": linux::hex(&r.path), "coverage": r.coverage, "job": r.job,
                    "watched": r.watched, "last_reconciled": r.last_reconciled, "poll": r.poll, "notebook_outputs": r.notebook_outputs, "shell_search": r.shell_search,
                })
            })
            .collect();
        let hits: Vec<_> = response
            .hits
            .iter()
            .map(|h| {
                let host = remote::hit_host(&h.id);
                let location = h.locations.iter().find(|l| l.kind != "media_coverage").map(|l| serde_json::json!({
                "kind": l.kind, "page": l.page, "cell": l.cell, "index": l.index,
                "line": l.line, "column": l.column, "start_ms": l.start_ms, "end_ms": l.end_ms,
                "bbox": [l.x, l.y, l.width, l.height], "confidence": l.confidence,
                "symbol": l.symbol, "oid": l.oid,
                "end_line": l.end_line, "end_column": l.end_column,
                "dependency_state": l.dependency_state,
                "dependency_path": String::from_utf8_lossy(&l.dependency_path),
                "dependency_path_bytes": linux::hex(&l.dependency_path),
            }));
                let media_coverage: Vec<_> = h.locations.iter()
                    .filter(|l| l.kind == "media_coverage")
                    .map(|l| serde_json::json!({"start_ms": l.start_ms, "end_ms": l.end_ms,
                        "speech": l.speech_coverage})).collect();
                serde_json::json!({
                    "id": h.id, "root": h.root, "workspace": h.workspace,
                    "path": String::from_utf8_lossy(&h.path), "path_bytes": linux::hex(&h.path),
                    "kind": h.kind, "revision": h.revision, "line": h.line, "offset": h.offset,
                    "snippet": h.snippet, "match_start": h.match_start, "match_end": h.match_end,
                    "state": h.state, "location": location, "evidence": h.evidence,
                    "media_coverage": media_coverage,
                    "source": if host.is_some() { "ssh" } else { "local" }, "host": host,
                })
            })
            .collect();
        let mut output = serde_json::json!({
            "daemon": true, "backend": "tantivy", "request_id": response.id,
            "roots": roots, "hits": hits, "cursor": response.cursor, "partial": response.partial,
            "files": response.files, "content_files": response.content_files, "bytes": response.bytes,
            "limit": response.limit, "generation": response.generation, "checkpoint": response.checkpoint,
            "pending": response.pending, "free": response.free, "watch_overflows": response.watch_overflows,
            "extraction_pending": response.extraction_pending, "rebuilding": response.rebuilding,
            "write_paused": response.write_paused,
            "enrichment_pending": response.enrichment_pending, "enrichment_partial": response.enrichment_partial,
            "sandbox_abi": response.sandbox_abi, "preview_png": linux::hex(&response.preview),
            "enrichment_pause": response.enrichment_pause, "vector_count": response.vector_count,
            "vector_failed": response.vector_failed,
            "models": serde_json::from_str::<serde_json::Value>(&response.model_status).unwrap_or_default(),
        });
        if let Some(coverage) = coverage {
            output["coverage"] = serde_json::json!(coverage);
        }
        println!("{output}");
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
        let host = remote::hit_host(&hit.id).map_or(String::new(), |host| format!("{host}:"));
        println!(
            "{host}{}:{}  [{}]  {}",
            safe(&String::from_utf8_lossy(&hit.path)),
            hit.line,
            hit.kind,
            hit.id
        );
        if let Some(loc) = hit.locations.first() {
            let position = match loc.kind.as_str() {
                "pdf_page" => format!("page {}", loc.page),
                "media" => format!("{}–{} ms", loc.start_ms, loc.end_ms),
                "notebook_cell" => format!("cell {}", loc.index),
                "symbol" => format!("{} at {}:{}", safe(&loc.symbol), loc.line, loc.column),
                "git_commit" => loc.oid.clone(),
                _ => loc.kind.clone(),
            };
            println!("  {position}");
        }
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
    if op == ipc::STATUS && (response.enrichment_pending > 0 || response.enrichment_partial > 0) {
        println!(
            "{} extraction jobs queued · {} files with partial extraction",
            response.enrichment_pending, response.enrichment_partial
        );
    }
    if !response.enrichment_pause.is_empty() {
        println!("Enrichment paused ({})", response.enrichment_pause);
    }
    if response.partial {
        println!("Coverage is partial. See devatlas status for root state.");
    }
    if let Some(coverage) = coverage {
        for item in coverage {
            println!(
                "{}: {} ({} ms){}",
                item.host,
                item.state,
                item.latency_ms,
                item.error
                    .as_ref()
                    .map_or(String::new(), |error| format!(" · {}", safe(error)))
            );
        }
    }
    if !response.cursor.is_empty() {
        println!("Next cursor {}", response.cursor);
    }
    if op == ipc::SEARCH && response.hits.is_empty() {
        println!("0 results");
    }
    let _ = io::Write::flush(&mut io::stdout());
}

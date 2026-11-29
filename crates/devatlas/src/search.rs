use crate::{
    catalog::{self, Root, Storage},
    ipc::{self, Hit, Message, Request, Response},
    linux, policy,
    projection::{self, Candidates, Rank},
    service::RequestBudget,
    sqlite::{
        self, Db, Stmt,
        Value::{Int, Text},
    },
};
use std::{fs::File, ops::Bound, path::Path};
use tantivy::{
    query::{BooleanQuery, EmptyQuery, Query as IndexQuery, QueryParser},
    Term,
};

#[derive(Debug)]
pub struct Failure(pub &'static str, pub &'static str);

impl From<sqlite::Error> for Failure {
    fn from(err: sqlite::Error) -> Self {
        match err.0 & 255 {
            9 => Self("deadline_exceeded", "query interrupted"),
            13 => Self("quota_exceeded", "index storage limit reached"),
            5 | 6 => Self("busy", "catalog busy, retry shortly"),
            _ => Self("unavailable", "catalog or search projection unavailable"),
        }
    }
}
pub type Result<T> = std::result::Result<T, Failure>;

pub fn root_info(root: Root) -> ipc::RootInfo {
    use std::os::unix::ffi::OsStrExt;
    ipc::RootInfo {
        id: root.id,
        workspace: root.workspace,
        path: root.path.as_os_str().as_bytes().to_vec(),
        coverage: root.coverage,
        job: root.job,
        watched: root.watched as u64,
        last_reconciled: root.last_scan as u64,
        poll: root.poll,
        notebook_outputs: root.notebook_outputs,
        shell_search: root.shell_search,
    }
}

pub fn status(storage: &Storage, request: &Request) -> Result<Response> {
    let db = storage.read()?;
    let roots = catalog::roots(&db)?
        .into_iter()
        .filter(|r| request.workspace.is_empty() || r.workspace == request.workspace)
        .map(root_info)
        .collect::<Vec<_>>();
    let mut response = Response {
        roots,
        ..Response::default()
    };
    if request.op == ipc::STATUS {
        let scope = &[Text(&request.workspace)];
        response.files = db.scalar(
            "SELECT count(*) FROM files f JOIN roots r ON r.id=f.root
            WHERE (?1='' OR r.workspace=?1) AND r.coverage!='revoked'",
            scope,
        )? as u64;
        response.content_files = db.scalar(
            "SELECT count(*) FROM revisions v INDEXED BY revisions_body
            JOIN files f ON f.id=v.id AND f.rev=v.rev JOIN roots r ON r.id=f.root
            WHERE v.body<>'' AND (?1='' OR r.workspace=?1) AND r.coverage!='revoked' ",
            scope,
        )? as u64;
        response.bytes = storage.bytes();
        response.free = linux::space(&storage.dir).min(linux::space(&storage.cache));
        response.limit = storage.limit;
        response.watch_overflows = db.scalar(
            "SELECT value FROM settings WHERE key='watch_overflows'",
            &[],
        )? as u64;
        response.pending = db.scalar("SELECT count(*) FROM changes", &[])? as u64;
        response.extraction_pending = db.scalar(
            "SELECT count(*) FROM extraction_jobs e JOIN roots r ON r.id=e.root
             WHERE (?1='' OR r.workspace=?1) AND r.coverage!='revoked'",
            scope,
        )? as u64;
        response.enrichment_pending = db.scalar(
            "SELECT count(*) FROM enrichments e
            JOIN files f ON f.id=e.id JOIN roots r ON r.id=f.root WHERE e.state='queued'
            AND (?1='' OR r.workspace=?1) AND r.coverage!='revoked'",
            scope,
        )? as u64;
        response.enrichment_partial = db.scalar("SELECT count(*) FROM enrichments e
            JOIN files f ON f.id=e.id JOIN roots r ON r.id=f.root WHERE e.state NOT IN ('queued','indexed')
            AND (?1='' OR r.workspace=?1) AND r.coverage!='revoked'", scope)? as u64;
        response.sandbox_abi = crate::worker::sandbox_abi().max(0) as u64;
        response.enrichment_pause = storage.enrichment_pause.read().unwrap().to_string();
        response.vector_count = db.scalar(
            "SELECT count(*) FROM vectors v JOIN roots r ON r.id=v.root
            WHERE (?1='' OR r.workspace=?1) AND r.coverage!='revoked'",
            scope,
        )? as u64;
        response.vector_failed = db.scalar(
            "SELECT count(*) FROM vector_jobs j JOIN files f ON f.id=j.file
            JOIN roots r ON r.id=f.root WHERE j.state='unavailable'
            AND (?1='' OR r.workspace=?1) AND r.coverage!='revoked'",
            scope,
        )? as u64;
        response.model_status = serde_json::to_string(&crate::packs::status(&storage.dir))
            .map_err(|_| Failure("unavailable", "model status unavailable"))?;
        let clock = storage.snapshot()?.clock;
        response.checkpoint = clock.sequence as u64;
        response.generation = clock.generation as u64;
        response.rebuilding = clock.seed >= 0;
        response.write_paused = storage
            .write_paused
            .load(std::sync::atomic::Ordering::Relaxed);
        response.partial = response.pending > 0
            || response.enrichment_pending > 0
            || response.enrichment_partial > 0
            || response.extraction_pending > 0
            || response
                .roots
                .iter()
                .any(|r| r.coverage != "current" || r.job != "succeeded")
            || response.rebuilding
            || response.write_paused;
    }
    Ok(response)
}

struct Filter {
    key: String,
    value: String,
}

fn tokens(input: &str) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            if ch != '"' && ch != '\\' {
                word.push('\\');
            }
            word.push(ch);
            escaped = false;
        } else {
            match ch {
                '\\' => escaped = true,
                '"' => quoted = !quoted,
                c if c.is_whitespace() && !quoted => {
                    if !word.is_empty() {
                        parts.push(std::mem::take(&mut word));
                    }
                }
                _ => word.push(ch),
            }
        }
    }
    if quoted {
        return Err(Failure("invalid_query", "unclosed quoted phrase"));
    }
    if escaped {
        word.push('\\');
    }
    if !word.is_empty() {
        parts.push(word);
    }
    if parts.len() > 32 {
        return Err(Failure("invalid_query", "too many query terms"));
    }
    Ok(parts)
}

fn timestamp(value: &str) -> Option<i64> {
    if let Ok(seconds) = value.parse::<i64>() {
        return seconds.checked_mul(1_000_000_000);
    }
    let mut parts = value.split('-').map(str::parse::<i64>);
    let (year, month, day) = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    if parts.next().is_some() || !(1970..=2261).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let leap = |n: i64| n % 4 == 0 && (n % 100 != 0 || n % 400 == 0);
    let lengths = [
        31,
        28 + i64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=lengths[month as usize - 1]).contains(&day) {
        return None;
    }
    let days = (1970..year).map(|y| 365 + i64::from(leap(y))).sum::<i64>()
        + lengths[..month as usize - 1].iter().sum::<i64>()
        + day
        - 1;
    days.checked_mul(86_400_000_000_000)
}

struct Query {
    terms: Vec<String>,
    filters: Vec<Filter>,
    regex: Option<regex::Regex>,
}
impl Query {
    fn parse(req: &Request) -> Result<Self> {
        if req.query.contains('\0') {
            return Err(Failure("invalid_query", "query contains a NUL"));
        }
        let mut filters = Vec::new();
        let mut terms = Vec::new();
        let regex = match req.mode {
            ipc::LEXICAL | ipc::SEMANTIC | ipc::HYBRID | ipc::IMAGE_EXAMPLE => {
                for token in tokens(&req.query)? {
                    match token.split_once(':') {
                        Some((
                            key @ ("name" | "path" | "kind" | "ext" | "project" | "after"
                            | "before" | "symbol" | "import" | "key" | "repo"),
                            value,
                        )) => {
                            if value.is_empty() {
                                return Err(Failure("invalid_query", "empty filter"));
                            }
                            filters.push(Filter {
                                key: key.into(),
                                value: value.into(),
                            });
                        }
                        _ => terms.push(token),
                    }
                }
                None
            }
            ipc::LITERAL if !req.query.is_empty() => None,
            ipc::REGEX if !req.query.is_empty() => Some(bounded_regex(&req.query, req.fold)?),
            _ => return Err(Failure("invalid_query", "literal or regex query is empty")),
        };
        Ok(Self {
            terms,
            filters,
            regex,
        })
    }
}

pub(crate) fn validate_remote_query(request: &Request) -> Result<()> {
    if Query::parse(request)?
        .filters
        .iter()
        .any(|filter| filter.key == "kind" && filter.value == "git")
    {
        return Err(Failure(
            "unsupported",
            "Git history is unavailable through remote search",
        ));
    }
    Ok(())
}

const ROWS: usize = 1024;
const SELECT: &str = "SELECT f.id,f.path,f.rev,f.dev,f.ino,f.size,f.mtime,f.ctime,f.kind,
    f.root,coalesce(e.state,r.state),r.body,rt.workspace,f.shown,f.name,
    e.body,e.anchors,e.generation";
const ENRICHMENT_JOIN: &str = "LEFT JOIN enrichments e ON e.id=f.id AND e.rev=f.rev";

struct MatchContext<'a> {
    req: &'a Request,
    query: &'a Query,
}

pub(crate) fn run(storage: &Storage, req: &Request, budget: &RequestBudget) -> Result<Response> {
    if req.shell_only && req.mode != ipc::LEXICAL {
        return Err(Failure(
            "unsupported",
            "Shell search only supports lexical queries",
        ));
    }
    let query = Query::parse(req)?;
    let db = storage.read()?;
    db.cancel_during(&|| budget.expired(), || {
        if query
            .filters
            .iter()
            .any(|f| f.key == "kind" && f.value == "git")
        {
            if req.shell_only
                || !req.cursor.is_empty()
                || query
                    .filters
                    .iter()
                    .any(|f| !matches!(f.key.as_str(), "kind" | "repo"))
            {
                return Err(Failure(
                    "unsupported",
                    "Git history supports workspace, root and repository scope",
                ));
            }
            let repo = query
                .filters
                .iter()
                .find(|f| f.key == "repo")
                .map(|f| f.value.as_str());
            let generation = db.scalar(
                "SELECT value FROM settings WHERE key='policy_generation'",
                &[],
            )?;
            let response = crate::git::search(&db, repo, req, &query.terms, budget)?;
            if db.scalar(
                "SELECT value FROM settings WHERE key='policy_generation'",
                &[],
            )? != generation
            {
                return Err(Failure(
                    "stale_cursor",
                    "root policy changed, restart this search",
                ));
            }
            return Ok(response);
        }
        if req.mode >= ipc::SEMANTIC {
            return semantic(storage, &db, req, &query, budget);
        }
        for _ in 0..2 {
            match run_query(storage, &db, req, &query, budget) {
                Err(Failure("stale_cursor", _)) if req.cursor.is_empty() && !budget.expired() => {}
                result => return result,
            }
        }
        run_query(storage, &db, req, &query, budget)
    })
}

fn run_query(
    storage: &Storage,
    db: &Db,
    req: &Request,
    query: &Query,
    budget: &RequestBudget,
) -> Result<Response> {
    let snapshot = storage.snapshot()?;
    let clock = snapshot.clock;
    db.exec("BEGIN")?;
    let all_roots = catalog::roots(db)?;
    let roots: Vec<_> = all_roots
        .iter()
        .filter(|r| {
            r.coverage != "revoked"
                && (!req.shell_only || r.shell_search)
                && (req.workspace.is_empty() || r.workspace == req.workspace)
                && (req.root.is_empty() || req.root == r.id)
        })
        .map(|r| (r, r.open().ok()))
        .collect();
    let policy = db.scalar(
        "SELECT value FROM settings WHERE key='policy_generation'",
        &[],
    )?;
    let mut identity = req.clone();
    identity.id = 0;
    identity.deadline_ms = 0;
    identity.cursor.clear();
    let mut signature = identity.encode();
    for n in [policy, clock.generation, clock.sequence, clock.seed] {
        signature.extend_from_slice(&n.to_be_bytes());
    }
    let scored = req.mode == ipc::LEXICAL && !query.terms.is_empty();
    if scored {
        // BM25 document frequencies can shift when compaction expunges deletes.
        for segment in snapshot.searcher.segment_readers() {
            signature.extend_from_slice(format!("{:?}", segment.segment_id()).as_bytes());
        }
    }
    let digest = linux::hex(&linux::digest(&signature)[..12]);
    let after = if req.cursor.is_empty() {
        None
    } else {
        Some(cursor(&req.cursor, &digest)?)
    };
    let index_query = candidate_query(&snapshot, &roots, req, query, after, scored)?;
    let candidates = snapshot
        .searcher
        .search(
            &*index_query,
            &Candidates {
                after: after.map(Rank::key),
                limit: ROWS + 1,
                scored,
                budget: budget.clone(),
            },
        )
        .map_err(|_| Failure("unavailable", "could not search the index"))?;
    if budget.expired() {
        return Err(Failure("deadline_exceeded", "query interrupted"));
    }
    let limit = if req.limit == 0 {
        20
    } else {
        req.limit as usize
    };
    let mut response = Response {
        generation: clock.generation as u64,
        checkpoint: clock.sequence as u64,
        partial: clock.seed >= 0
            || db.scalar(
                "SELECT EXISTS(SELECT 1 FROM changes WHERE seq>?1)",
                &[Int(clock.sequence)],
            )? != 0
            || roots.iter().any(|(root, fd)| {
                fd.is_none() || root.coverage != "current" || root.job != "succeeded"
            }),
        ..Response::default()
    };
    let context = MatchContext { req, query };
    let mut last: Option<Rank> = None;
    let mut stmt = db.prepare(&format!(
        "{SELECT} FROM files f JOIN roots rt ON rt.id=f.root
        JOIN revisions r ON r.id=f.id AND r.rev=f.rev {ENRICHMENT_JOIN} WHERE f.id=?1 AND f.rev=?2
        AND rt.coverage!='revoked'"
    ))?;
    for (examined, rank) in candidates.into_iter().enumerate() {
        if budget.expired() {
            return Err(Failure("deadline_exceeded", "query interrupted"));
        }
        if examined >= ROWS || response.hits.len() >= limit {
            response.partial |= examined >= ROWS;
            let key = last.expect("page exhaustion follows a candidate");
            response.cursor = format!("{digest}.{}.{}", key.score, key.id);
            break;
        }
        last = Some(rank);
        stmt.bind(&[Int(rank.id as i64), Int(rank.revision as i64)])?;
        if stmt.next()? {
            if let Some(hit) = candidate(&stmt, &roots, &context)? {
                response.hits.push(hit);
            }
        }
    }
    if req.shell_only {
        for hit in &mut response.hits {
            hit.snippet.clear();
            hit.match_start = 0;
            hit.match_end = 0;
        }
    }
    drop(stmt);
    db.exec("COMMIT")?;
    if db.scalar(
        "SELECT value FROM settings WHERE key='policy_generation'",
        &[],
    )? != policy
    {
        return Err(Failure(
            "stale_cursor",
            "root policy changed, restart this search",
        ));
    }
    Ok(response)
}

fn cursor(encoded: &str, digest: &str) -> Result<Rank> {
    let stale = || Failure("stale_cursor", "query, scope or index changed");
    let mut components = encoded.split('.');
    if components.next() != Some(digest) {
        return Err(stale());
    }
    let score = components
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(stale)?;
    let id = components
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(stale)?;
    if components.next().is_some() {
        return Err(stale());
    }
    Ok(Rank {
        score,
        id,
        revision: 0,
    })
}

fn candidate_query(
    snapshot: &projection::Snapshot,
    roots: &[(&Root, Option<File>)],
    req: &Request,
    query: &Query,
    after: Option<Rank>,
    scored: bool,
) -> Result<Box<dyn IndexQuery>> {
    let fields = snapshot.fields;
    let scopes: Vec<_> = roots
        .iter()
        .filter(|(root, fd)| {
            fd.is_some()
                && query
                    .filters
                    .iter()
                    .filter(|f| f.key == "project")
                    .all(|f| root.workspace == f.value)
        })
        .map(|(root, _)| projection::term(fields.root, &root.id))
        .collect();
    if scopes.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }
    let scope = if scopes.len() == 1 {
        scopes.into_iter().next().unwrap()
    } else {
        Box::new(BooleanQuery::union(scopes))
    };
    let mut parts = vec![scope];
    for filter in &query.filters {
        let value = filter.value.to_lowercase();
        let part = match filter.key.as_str() {
            "name" => projection::term(fields.name_exact, &value),
            "path" | "repo" => projection::term(fields.path_prefix, &value),
            "kind" => projection::term(fields.kind, &value),
            "ext" => projection::term(fields.ext, value.trim_start_matches('.')),
            "project" => continue,
            "key" => projection::term(fields.anchor_name, &format!("config_key:{value}")),
            "symbol" | "import" => {
                projection::term(fields.anchor_name, &format!("{}:{value}", filter.key))
            }
            "after" | "before" => {
                let time = timestamp(&value)
                    .ok_or(Failure("invalid_query", "use YYYY-MM-DD or Unix seconds"))?;
                let term = Term::from_field_i64(fields.mtime, time);
                if filter.key == "after" {
                    projection::numeric_range(Bound::Included(term), Bound::Unbounded)
                } else {
                    projection::numeric_range(Bound::Unbounded, Bound::Excluded(term))
                }
            }
            _ => unreachable!(),
        };
        parts.push(part);
    }
    if let Some(rank) = after.filter(|_| !scored) {
        parts.push(projection::numeric_range(
            Bound::Excluded(Term::from_field_u64(fields.id, rank.id)),
            Bound::Unbounded,
        ));
    }
    if scored {
        let mut parser = QueryParser::for_index(
            snapshot.searcher.index(),
            vec![fields.name, fields.path, fields.body, fields.symbols],
        );
        parser.set_conjunction_by_default();
        parser.set_field_boost(fields.name, 8.0);
        parser.set_field_boost(fields.path, 3.0);
        parser.set_field_boost(fields.symbols, 0.3);
        let escaped = query
            .terms
            .iter()
            .map(|term| format!("\"{}\"", term.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(" ");
        parts.push(
            parser
                .parse_query(&escaped)
                .map_err(|_| Failure("invalid_query", "could not parse lexical query"))?,
        );
    }
    if req.mode == ipc::LITERAL {
        let chars: Vec<_> = req.query.to_lowercase().chars().collect();
        if chars.len() >= 3 {
            let mut seen = std::collections::BTreeSet::new();
            for gram in chars.windows(3).step_by((chars.len() / 32).max(1)) {
                let term: String = gram.iter().collect();
                if seen.insert(term.clone()) {
                    parts.push(projection::term(fields.literal, &term));
                }
            }
        } else {
            parts.push(projection::term(fields.has_body, "yes"));
        }
    }
    if req.mode == ipc::REGEX {
        parts.push(projection::term(fields.has_body, "yes"));
    }
    Ok(projection::must(parts))
}

fn validate(root: &Root, dir: &File, relative: &Path, stmt: &Stmt<'_>) -> bool {
    if !matches!(policy::path_allowed(dir, relative), Ok(true)) {
        return false;
    }
    let Ok(file) = linux::open_beneath(dir, relative, false) else {
        return false;
    };
    let Ok(readable) = linux::readable(&file) else {
        return false;
    };
    // Reopen the approved root to reject an unmounted or replaced path while serving a result.
    if root.open().is_err() {
        return false;
    }
    readable
        .metadata()
        .map(|m| catalog::stamp(stmt, 3) == m.into())
        .unwrap_or(false)
}

fn candidate(
    stmt: &Stmt<'_>,
    roots: &[(&Root, Option<File>)],
    context: &MatchContext<'_>,
) -> Result<Option<Hit>> {
    let root_id = stmt.text(9);
    let Some((root, Some(dir))) = roots.iter().find(|(r, _)| r.id == root_id) else {
        return Ok(None);
    };
    let relative = linux::path(stmt.blob(1));
    let body = stmt.text(11);
    if !validate(root, dir, relative, stmt) {
        return Ok(None);
    }
    let req = context.req;
    let locate = |body: &str| match req.mode {
        ipc::LITERAL => find_text(body, &req.query, req.fold),
        ipc::REGEX => context
            .query
            .regex
            .as_ref()
            .unwrap()
            .find(body)
            .map(|m| (m.start(), m.end())),
        _ => context
            .query
            .terms
            .iter()
            .find_map(|term| find_text(body, term, true)),
    };
    let selectors: Vec<_> = context
        .query
        .filters
        .iter()
        .filter(|f| matches!(f.key.as_str(), "symbol" | "import" | "key"))
        .collect();
    let found = locate(&body);
    let mut spans = spans(stmt);
    if !spans.is_empty() {
        let extracted = stmt.text(15);
        for (index, span) in spans.drain(..).enumerate() {
            if let Some(chunk) = extracted.get(span.start..span.end) {
                let matched = locate(chunk);
                let selected = selectors.iter().all(|f| {
                    (f.key == span.anchor.kind
                        || f.key == "key" && span.anchor.kind == "config_key")
                        && f.value.to_lowercase() == span.anchor.symbol.to_lowercase()
                });
                if selected && (matched.is_some() || !selectors.is_empty()) {
                    let mut hit =
                        enriched_hit(stmt, root, relative, chunk, matched, index, span.anchor);
                    dependency(
                        &mut hit,
                        root,
                        dir,
                        relative,
                        roots
                            .iter()
                            .map(|(root, _)| *root)
                            .filter(|other| req.root.is_empty() || other.id == req.root),
                    );
                    return Ok(Some(hit));
                }
            }
        }
    }
    if !selectors.is_empty() || (req.mode != ipc::LEXICAL && found.is_none()) {
        return Ok(None);
    }
    Ok(Some(to_hit(stmt, root, relative, &body, found)))
}

fn find_text(body: &str, query: &str, fold: bool) -> Option<(usize, usize)> {
    if !fold {
        return body
            .find(query)
            .map(|offset| (offset, offset + query.len()));
    }
    if body.is_ascii() && query.is_ascii() {
        return body
            .to_ascii_lowercase()
            .find(&query.to_ascii_lowercase())
            .map(|offset| (offset, offset + query.len()));
    }
    let lower = query.to_lowercase();
    let folded = body.to_lowercase();
    let start = folded.find(&lower)?;
    let end = start + lower.len();
    let mut original = 0;
    let mut consumed = 0;
    let mut from = None;
    for (offset, ch) in body.char_indices() {
        let last = consumed;
        consumed += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
        if from.is_none() && start < consumed {
            from = Some(offset);
        }
        original = offset + ch.len_utf8();
        if last < end && end <= consumed {
            break;
        }
    }
    Some((from?, original))
}

fn to_hit(
    stmt: &Stmt<'_>,
    root: &Root,
    relative: &Path,
    body: &str,
    found: Option<(usize, usize)>,
) -> Hit {
    use std::os::unix::ffi::OsStrExt;
    let mut hit = Hit {
        root: root.id.clone(),
        workspace: root.workspace.clone(),
        path: root.path.join(relative).as_os_str().as_bytes().to_vec(),
        revision: stmt.int(2) as u64,
        kind: stmt.text(8),
        state: stmt.text(10),
        ..Hit::default()
    };
    if let Some((start, end)) = found {
        hit.offset = start as u64;
        hit.line = body[..start].bytes().filter(|b| *b == b'\n').count() as u64 + 1;
        let mut snippet_start = body[..start]
            .rfind('\n')
            .map_or(0, |n| n + 1)
            .max(start.saturating_sub(192));
        while !body.is_char_boundary(snippet_start) {
            snippet_start += 1;
        }
        let mut snippet_end = end
            .max(start)
            .saturating_add(160)
            .min(body.len())
            .min(snippet_start + 2048);
        while !body.is_char_boundary(snippet_end) {
            snippet_end -= 1;
        }
        hit.snippet = body[snippet_start..snippet_end].to_owned();
        hit.match_start = (start - snippet_start) as u64;
        hit.match_end = (end.min(snippet_end) - snippet_start) as u64;
    }
    hit.id = format!(
        "{}.{}.{}-{}",
        stmt.int(0),
        stmt.int(2),
        hit.offset,
        found.map_or(0, |(start, end)| end - start + 1)
    );
    hit
}

fn spans(stmt: &Stmt<'_>) -> Vec<crate::enrichment::Span> {
    serde_json::from_str(&stmt.text(16)).unwrap_or_default()
}

fn media_coverage(hit: &mut Hit, row: &Stmt<'_>) {
    if !matches!(hit.kind.as_str(), "audio" | "video") {
        return;
    }
    hit.locations.extend(
        spans(row)
            .into_iter()
            .filter_map(|span| {
                let a = span.anchor;
                (a.kind == "media_coverage").then(|| ipc::Location {
                    kind: a.kind,
                    start_ms: a.start_ms,
                    end_ms: a.end_ms,
                    speech_coverage: a.speech_coverage,
                    ..ipc::Location::default()
                })
            })
            .take(16),
    );
}

fn enriched_hit(
    stmt: &Stmt<'_>,
    root: &Root,
    relative: &Path,
    body: &str,
    matched: Option<(usize, usize)>,
    index: usize,
    anchor: crate::extract::Anchor,
) -> Hit {
    let mut hit = to_hit(stmt, root, relative, body, matched);
    if matched.is_none() {
        hit.snippet = body[..body.floor_char_boundary(2048)].into();
    }
    hit.line = anchor.line.into();
    hit.id = format!("e.{}.{}.{}.{index}", stmt.int(0), stmt.int(2), stmt.int(17));
    hit.locations.push(ipc::Location {
        kind: anchor.kind,
        page: anchor.page.into(),
        cell: anchor.cell,
        index: anchor.index.into(),
        line: anchor.line.into(),
        column: anchor.column.into(),
        start_ms: anchor.start_ms,
        end_ms: anchor.end_ms,
        x: anchor.bbox[0].into(),
        y: anchor.bbox[1].into(),
        width: anchor.bbox[2].into(),
        height: anchor.bbox[3].into(),
        confidence: anchor.confidence.into(),
        symbol: anchor.symbol,
        oid: anchor.oid,
        end_line: anchor.end_line.into(),
        end_column: anchor.end_column.into(),
        speech_coverage: anchor.speech_coverage,
        ..ipc::Location::default()
    });
    hit
}

fn dependency<'a>(
    hit: &mut Hit,
    root: &Root,
    dir: &File,
    relative: &Path,
    candidates: impl Iterator<Item = &'a Root>,
) {
    use std::os::unix::ffi::OsStrExt;
    if let Some(location) = hit.locations.first_mut().filter(|l| l.kind == "import") {
        let (mut state, candidate) = crate::code::dependency(dir, relative, &location.symbol);
        let mut path = candidate.map(|p| root.path.join(p));
        if path.is_none() && relative.extension().is_some_and(|s| s == "go") {
            let mut external = candidates
                .filter(|r| {
                    r.id != root.id && r.workspace == root.workspace && r.coverage != "revoked"
                })
                .filter_map(|other| {
                    let directory = other.open().ok()?;
                    let module =
                        crate::code::go_manifest(&directory, Path::new(""), &location.symbol)?;
                    Some(other.path.join(module))
                });
            if let Some(target) = external.next() {
                if external.next().is_some() {
                    state = "ambiguous";
                } else {
                    state = "resolved";
                    path = Some(target);
                }
            }
        }
        location.dependency_state = state.into();
        location.dependency_path = path
            .map(|p| p.as_os_str().as_bytes().to_vec())
            .unwrap_or_default();
    }
}

pub fn get_hit(storage: &Storage, request: &Request) -> Result<Response> {
    if request.shell_only && (request.hit.starts_with("g.") || request.hit.starts_with("v.")) {
        return Err(Failure(
            "unsupported",
            "Shell search only activates lexical hits",
        ));
    }
    if let Some(key) = request.hit.strip_prefix("v.") {
        let key = key
            .parse()
            .map_err(|_| Failure("invalid_request", "invalid semantic result ID"))?;
        let db = storage.read()?;
        let roots = catalog::roots(&db)?;
        let refs = roots.iter().collect::<Vec<_>>();
        let hit = vector_hit(storage, &db, request, &refs, key, None)?.ok_or(Failure(
            "stale_revision",
            "semantic result is no longer available",
        ))?;
        if db.scalar(
            "SELECT EXISTS(SELECT 1 FROM roots WHERE id=?1 AND coverage!='revoked')",
            &[Text(&hit.root)],
        )? == 0
        {
            return Err(Failure(
                "stale_revision",
                "semantic result is no longer available",
            ));
        }
        return Ok(Response {
            hits: vec![hit],
            ..Response::default()
        });
    }
    if request.hit.starts_with("g.") {
        return crate::git::get_hit(&storage.read()?, request);
    }
    let (identity, locator) = if let Some(id) = request.hit.strip_prefix("e.") {
        let (first, index) = id
            .rsplit_once('.')
            .ok_or(Failure("invalid_request", "invalid locator"))?;
        let (identity, generation) = first
            .rsplit_once('.')
            .ok_or(Failure("invalid_request", "invalid generation"))?;
        let (id, rev) = identity
            .split_once('.')
            .ok_or(Failure("invalid_request", "invalid locator identity"))?;
        let invalid = |_| Failure("invalid_request", "invalid locator identifier");
        (
            (
                id.parse::<i64>().map_err(invalid)?,
                rev.parse::<i64>().map_err(invalid)?,
                0,
                0,
            ),
            Some((
                generation.parse::<i64>().map_err(invalid)?,
                index.parse::<usize>().map_err(invalid)?,
            )),
        )
    } else {
        (
            parse_hit(&request.hit).ok_or(Failure("invalid_request", "invalid hit identifier"))?,
            None,
        )
    };
    let (id, rev, offset, len) = identity;
    let db = storage.read()?;
    let roots = catalog::roots(&db)?;
    let mut stmt = db.prepare(&format!(
        "{SELECT} FROM files f JOIN roots rt ON rt.id=f.root
        JOIN revisions r ON r.id=f.id AND r.rev=f.rev {ENRICHMENT_JOIN} WHERE f.id=?1 AND f.rev=?2
        AND rt.coverage!='revoked' AND (?3='' OR rt.workspace=?3) AND (?4='' OR rt.id=?4)"
    ))?;
    stmt.bind(&[
        Int(id),
        Int(rev),
        Text(&request.workspace),
        Text(&request.root),
    ])?;
    let stale = || Failure("stale_revision", "hit is no longer valid");
    if !stmt.next()? {
        return Err(stale());
    }
    let root_id = stmt.text(9);
    let root = roots
        .iter()
        .find(|r| r.id == root_id && (!request.shell_only || r.shell_search))
        .ok_or_else(stale)?;
    let dir = root.open().map_err(|_| stale())?;
    let relative = linux::path(stmt.blob(1));
    if !validate(root, &dir, relative, &stmt) {
        return Err(stale());
    }
    let body = stmt.text(11);
    let found = if len == 0 {
        None
    } else {
        let end = offset.checked_add(len - 1).ok_or_else(stale)?;
        if !body.is_char_boundary(offset) || !body.is_char_boundary(end) {
            return Err(stale());
        }
        Some((offset, end))
    };
    let mut hit = if let Some((generation, index)) = locator {
        if stmt.int(17) != generation {
            return Err(stale());
        }
        let span = spans(&stmt).into_iter().nth(index).ok_or_else(stale)?;
        let body = stmt.text(15);
        let chunk = body.get(span.start..span.end).ok_or_else(stale)?;
        enriched_hit(&stmt, root, relative, chunk, None, index, span.anchor)
    } else {
        let mut hit = to_hit(&stmt, root, relative, &body, found);
        if found.is_none() {
            hit.snippet = body[..body.floor_char_boundary(2048)].to_owned();
        }
        hit
    };
    media_coverage(&mut hit, &stmt);
    dependency(
        &mut hit,
        root,
        &dir,
        relative,
        roots
            .iter()
            .filter(|other| request.root.is_empty() || other.id == request.root),
    );
    if request.op == ipc::RESOLVE || request.shell_only {
        hit.snippet.clear();
        hit.match_start = 0;
        hit.match_end = 0;
    }
    drop(stmt);
    if db.scalar(
        "SELECT EXISTS(SELECT 1 FROM roots WHERE id=?1 AND coverage!='revoked' AND (?2=0 OR shell_search=1))",
        &[Text(&root_id), Int(request.shell_only as i64)],
    )? == 0
    {
        return Err(stale());
    }
    Ok(Response {
        hits: vec![hit],
        ..Response::default()
    })
}

fn parse_hit(hit: &str) -> Option<(i64, i64, usize, usize)> {
    let (id, rest) = hit.split_once('.')?;
    let (rev, span) = rest.split_once('.')?;
    let (offset, len) = span.split_once('-')?;
    Some((
        id.parse().ok()?,
        rev.parse().ok()?,
        offset.parse().ok()?,
        len.parse().ok()?,
    ))
}

fn bounded_regex(pattern: &str, fold: bool) -> Result<regex::Regex> {
    regex::RegexBuilder::new(pattern)
        .case_insensitive(fold)
        .size_limit(512 * 1024)
        .dfa_size_limit(512 * 1024)
        .nest_limit(64)
        .build()
        .map_err(|_| Failure("invalid_query", "invalid or unsupported regular expression"))
}

pub(crate) fn inspect(storage: &Storage, request: &Request) -> Result<Response> {
    use std::path::Component;
    let absolute = linux::path(&request.path);
    if !absolute.is_absolute() || absolute.components().any(|p| p == Component::ParentDir) {
        return Err(Failure(
            "invalid_request",
            "a native absolute path is required",
        ));
    }
    let db = storage.read()?;
    let denied = || Failure("permission_denied", "path is outside current root grants");
    let roots = catalog::roots(&db)?;
    let root = roots
        .into_iter()
        .find(|root| {
            root.coverage != "revoked"
                && absolute.starts_with(&root.path)
                && (request.root.is_empty() || request.root == root.id)
                && (request.workspace.is_empty() || request.workspace == root.workspace)
        })
        .ok_or_else(denied)?;
    let dir = root.open().map_err(|_| denied())?;
    let relative = absolute.strip_prefix(&root.path).map_err(|_| denied())?;
    let directory = linux::open_beneath(&dir, relative, true).is_ok();
    if relative.as_os_str().is_empty() || directory {
        if !relative.as_os_str().is_empty()
            && !matches!(policy::path_allowed_as(&dir, relative, true), Ok(true))
        {
            return Err(denied());
        }
        return Ok(Response {
            roots: vec![root_info(root)],
            ..Response::default()
        });
    }
    let mut row = db.prepare(&format!(
        "{SELECT} FROM files f JOIN roots rt ON rt.id=f.root
        JOIN revisions r ON r.id=f.id AND r.rev=f.rev {ENRICHMENT_JOIN}
        WHERE f.root=?1 AND f.path=?2 AND rt.coverage!='revoked'"
    ))?;
    use crate::sqlite::Value::Blob;
    use std::os::unix::ffi::OsStrExt;
    row.bind(&[Text(&root.id), Blob(relative.as_os_str().as_bytes())])?;
    if !row.next()? || !validate(&root, &dir, relative, &row) {
        return Err(Failure(
            "stale_revision",
            "the file is unavailable in the index",
        ));
    }
    let mut hit = to_hit(&row, &root, relative, &row.text(11), None);
    let body = row.text(11);
    hit.snippet = body[..body.floor_char_boundary(2048)].to_owned();
    let root_id = root.id.clone();
    drop(row);
    if db.scalar(
        "SELECT EXISTS(SELECT 1 FROM roots WHERE id=?1 AND coverage!='revoked')",
        &[Text(&root_id)],
    )? == 0
    {
        return Err(denied());
    }
    Ok(Response {
        hits: vec![hit],
        roots: vec![root_info(root)],
        ..Response::default()
    })
}

pub(crate) fn preview(
    storage: &Storage,
    request: &Request,
    budget: &RequestBudget,
) -> Result<Response> {
    let mut response = get_hit(storage, request)?;
    let Some(hit) = response.hits.first_mut() else {
        return Ok(response);
    };
    if !matches!(hit.kind.as_str(), "pdf" | "image") {
        return Ok(response);
    }
    let db = storage.read()?;
    let stale = || Failure("stale_revision", "preview revision is unavailable");
    let root = catalog::roots(&db)?
        .into_iter()
        .find(|r| r.id == hit.root && r.coverage != "revoked")
        .ok_or_else(stale)?;
    let relative = linux::path(&hit.path)
        .strip_prefix(&root.path)
        .map_err(|_| stale())?;
    let dir = root.open().map_err(|_| stale())?;
    let file = linux::open_beneath(&dir, relative, false)
        .and_then(|f| linux::readable(&f))
        .map_err(|_| stale())?;
    let stamp =
        catalog::stamp_by_path(&db, &root.id, relative, hit.revision as i64)?.ok_or_else(stale)?;
    if file
        .metadata()
        .map_or(true, |m| crate::linux::Stamp::from(m) != stamp)
        || stamp.size > 256 * 1024 * 1024
    {
        return Err(stale());
    }
    let page = hit
        .locations
        .first()
        .map_or(1, |loc| loc.page.max(1))
        .to_string();
    let args: &[&str] = if hit.kind == "pdf" {
        &[
            "-q",
            "-f",
            &page,
            "-l",
            &page,
            "-singlefile",
            "-scale-to",
            "700",
            "-png",
            "-",
        ]
    } else {
        &[
            "-v",
            "error",
            "-nostdin",
            "-threads",
            "1",
            "-max_pixels",
            "20000000",
            "-max_alloc",
            "41943040",
            "-protocol_whitelist",
            "fd",
            "-i",
            "fd:",
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-vf",
            "scale=700:700:force_original_aspect_ratio=decrease",
            "-threads",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            "png",
            "pipe:1",
        ]
    };
    let tool = if hit.kind == "pdf" {
        "/usr/bin/pdftoppm"
    } else {
        "/usr/bin/ffmpeg"
    };
    let png = crate::worker::run(
        tool,
        args,
        file,
        400 * 1024,
        std::time::Duration::from_secs(5),
        || budget.expired(),
    )
    .map_err(|_| Failure("unavailable", "isolated image preview is unavailable"))?;
    get_hit(storage, request)?;
    if png.starts_with(b"\x89PNG\r\n\x1a\n") {
        response.preview = png;
    }
    Ok(response)
}

fn semantic(
    storage: &Storage,
    db: &Db,
    req: &Request,
    query: &Query,
    budget: &RequestBudget,
) -> Result<Response> {
    use crate::inference::{self, Space};
    use std::time::{Duration, Instant};
    let hybrid = req.mode == ipc::HYBRID;
    if !req.cursor.is_empty() {
        return Err(Failure(
            "unsupported",
            "semantic results are bounded to one page",
        ));
    }
    let policy_generation = db.scalar(
        "SELECT value FROM settings WHERE key='policy_generation'",
        &[],
    )?;
    let limit = if req.limit == 0 {
        20
    } else {
        req.limit as usize
    };
    let mut lexical = Response::default();
    if hybrid {
        let mut ordinary = req.clone();
        ordinary.mode = ipc::LEXICAL;
        ordinary.limit = req.limit.max(48);
        lexical = run_query(storage, db, &ordinary, query, budget)?;
    }
    let meaningful = !query.terms.is_empty() || req.mode == ipc::IMAGE_EXAMPLE;
    if !meaningful {
        if hybrid {
            lexical.hits.truncate(limit);
            lexical.cursor.clear();
            return Ok(lexical);
        }
        return Err(Failure(
            "invalid_query",
            "provide text or an approved image example",
        ));
    }
    let spaces = [Space::Text, Space::Clip];
    let available: Vec<_> = spaces
        .into_iter()
        .filter_map(|space| {
            if req.mode == ipc::IMAGE_EXAMPLE && space != Space::Clip {
                return None;
            }
            inference::fingerprint(&storage.dir, space).map(|fingerprint| (space, fingerprint))
        })
        .collect();
    if available.is_empty() {
        if hybrid {
            lexical.hits.truncate(limit);
            lexical.cursor.clear();
            return Ok(lexical);
        }
        return Err(Failure(
            "unavailable",
            "install a verified CPU pack and the encoder runtime",
        ));
    }
    let Ok(_lane) = crate::vectors::FOREGROUND.try_lock() else {
        if hybrid {
            lexical.partial = true;
            lexical.hits.truncate(limit);
            lexical.cursor.clear();
            return Ok(lexical);
        }
        return Err(Failure("busy", "CPU encoder is serving another query"));
    };
    let all_roots = catalog::roots(db)?;
    let roots: Vec<_> = all_roots
        .iter()
        .filter(|r| {
            r.coverage != "revoked"
                && (req.root.is_empty() || r.id == req.root)
                && (req.workspace.is_empty() || r.workspace == req.workspace)
                && query
                    .filters
                    .iter()
                    .filter(|f| f.key == "project")
                    .all(|f| f.value == r.workspace)
        })
        .collect();
    let pixels = if req.mode == ipc::IMAGE_EXAMPLE {
        let source = inspect(storage, req)?
            .hits
            .into_iter()
            .next()
            .filter(|hit| hit.kind == "image")
            .ok_or(Failure(
                "invalid_request",
                "example must be an approved indexed image",
            ))?;
        let root = roots.iter().find(|r| r.id == source.root).ok_or(Failure(
            "permission_denied",
            "example is outside the search scope",
        ))?;
        let dir = root
            .open()
            .map_err(|_| Failure("stale_revision", "example root is unavailable"))?;
        let relative = linux::path(&source.path)
            .strip_prefix(&root.path)
            .map_err(|_| Failure("permission_denied", "example is outside the search scope"))?;
        let file = linux::open_beneath(&dir, relative, false)
            .and_then(|f| linux::readable(&f))
            .map_err(|_| Failure("stale_revision", "image example changed"))?;
        let stamp = catalog::stamp_by_path(db, &root.id, relative, source.revision as i64)?
            .ok_or(Failure("stale_revision", "image example changed"))?;
        if source.path != req.path
            || file
                .metadata()
                .map_or(true, |m| linux::Stamp::from(m) != stamp)
            || stamp.size > 256 * 1024 * 1024
        {
            return Err(Failure("stale_revision", "image example changed"));
        }
        let input = crate::extract::Input {
            file: &file,
            deadline: Instant::now() + Duration::from_secs(4),
            cancelled: &|| budget.expired(),
        };
        let pixels = crate::vectors::image_bytes(&input)
            .map_err(|_| Failure("unavailable", "image example could not be decoded"))?;
        inspect(storage, req)?;
        Some(pixels)
    } else {
        None
    };
    let text = [query.terms.join(" ")];
    let mut channels = Vec::new();
    let mut partial = false;
    for (space, fingerprint) in available {
        if budget.expired() {
            break;
        }
        let cancelled = || budget.expired();
        let encoded = match &pixels {
            Some(bytes) => inference::image(&storage.dir, bytes, Duration::from_secs(6), cancelled),
            None => inference::query(
                &storage.dir,
                space,
                &text,
                Duration::from_secs(6),
                cancelled,
            ),
        };
        let Ok(encoded) = encoded else {
            partial = true;
            continue;
        };
        partial |= encoded.truncated[0];
        let (keys, limited) = crate::vectors::candidates(
            storage,
            db,
            &roots,
            (space, fingerprint),
            &encoded.vectors[0],
            !query.filters.is_empty(),
            &cancelled,
        )?;
        partial |= limited;
        let mut hits = Vec::new();
        let mut paths = std::collections::HashSet::new();
        for key in keys {
            if budget.expired() {
                break;
            }
            if let Some(hit) = vector_hit(storage, db, req, &roots, key, Some(query))? {
                if paths.insert(hit.path.clone()) {
                    hits.push(hit);
                }
            }
        }
        channels.push(hits);
    }
    if budget.expired() {
        return Err(Failure("deadline_exceeded", "semantic query interrupted"));
    }
    if channels.is_empty() && !hybrid {
        return Err(Failure(
            "unavailable",
            "CPU encoder could not load the model",
        ));
    }
    if db.scalar(
        "SELECT value FROM settings WHERE key='policy_generation'",
        &[],
    )? != policy_generation
    {
        return Err(Failure(
            "stale_cursor",
            "root policy changed, restart this search",
        ));
    }
    let phrase = query.terms.join(" ").to_lowercase();
    let exact_intent = |hit: &Hit| {
        let name = linux::path(&hit.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase();
        name == phrase
            || String::from_utf8_lossy(&hit.path).to_lowercase() == phrase
            || hit
                .locations
                .first()
                .is_some_and(|l| l.kind == "symbol" && l.symbol.to_lowercase() == phrase)
    };
    let mut ranks = std::collections::BTreeMap::<Vec<u8>, (Hit, f64, bool)>::new();
    let mut fuse = |hits: Vec<Hit>, lexical: bool| {
        for (index, mut hit) in hits.into_iter().enumerate() {
            let exact = lexical && exact_intent(&hit);
            if lexical && hit.evidence.is_empty() {
                hit.evidence = "lexical".into();
            }
            let entry = ranks
                .entry(hit.path.clone())
                .or_insert((hit.clone(), 0.0, false));
            if exact || entry.0.locations.is_empty() && !hit.locations.is_empty() {
                entry.0 = hit;
            }
            entry.1 += 1.0 / (61 + index) as f64;
            entry.2 |= exact;
        }
    };
    fuse(std::mem::take(&mut lexical.hits), true);
    for hits in channels {
        fuse(hits, false);
    }
    let mut hits: Vec<_> = ranks.into_values().collect();
    hits.sort_by(|(a, ar, ae), (b, br, be)| {
        be.cmp(ae)
            .then_with(|| br.total_cmp(ar))
            .then_with(|| a.path.cmp(&b.path))
    });
    lexical.hits = hits
        .into_iter()
        .take(limit)
        .map(|(hit, _, _)| hit)
        .collect();
    lexical.cursor.clear();
    lexical.partial |= partial;
    Ok(lexical)
}

fn vector_hit(
    storage: &Storage,
    db: &Db,
    req: &Request,
    roots: &[&Root],
    key: i64,
    query: Option<&Query>,
) -> Result<Option<Hit>> {
    use crate::inference::{self, Space};
    let mut row = db.prepare(&format!(
        "{SELECT},v.space,v.fingerprint,v.anchor,v.offset,v.end,f.ext,f.mtime
         FROM vectors v JOIN files f ON f.id=v.file AND f.rev=v.rev
         JOIN roots rt ON rt.id=f.root JOIN revisions r ON r.id=f.id AND r.rev=f.rev
         {ENRICHMENT_JOIN} WHERE v.id=?1 AND rt.coverage!='revoked'
         AND v.generation=coalesce(e.generation,0)"
    ))?;
    row.bind(&[Int(key)])?;
    if !row.next()? {
        return Ok(None);
    }
    let space = if row.int(18) == 1 {
        Space::Text
    } else {
        Space::Clip
    };
    if inference::fingerprint(&storage.dir, space) != Some(row.int(19)) {
        return Ok(None);
    }
    let root_id = row.text(9);
    let Some(root) = roots.iter().find(|r| {
        r.id == root_id
            && (req.root.is_empty() || r.id == req.root)
            && (req.workspace.is_empty() || r.workspace == req.workspace)
    }) else {
        return Ok(None);
    };
    let relative = linux::path(row.blob(1));
    let anchor = usize::try_from(row.int(20))
        .ok()
        .and_then(|index| spans(&row).into_iter().nth(index).map(|span| (index, span)));
    if let Some(query) = query {
        let matches = query.filters.iter().all(|filter| {
            let value = filter.value.to_lowercase();
            match filter.key.as_str() {
                "name" => row.text(14) == value,
                "path" | "repo" => std::path::Path::new(&row.text(13)).starts_with(&value),
                "kind" => row.text(8) == value,
                "ext" => row.text(23) == value.trim_start_matches('.'),
                "project" => root.workspace == filter.value,
                "after" => timestamp(&value).is_some_and(|time| row.int(24) >= time),
                "before" => timestamp(&value).is_some_and(|time| row.int(24) < time),
                "key" => anchor.as_ref().is_some_and(|(_, span)| {
                    span.anchor.kind == "config_key" && span.anchor.symbol.to_lowercase() == value
                }),
                "import" | "symbol" => anchor.as_ref().is_some_and(|(_, span)| {
                    span.anchor.kind == filter.key && span.anchor.symbol.to_lowercase() == value
                }),
                _ => false,
            }
        });
        if !matches {
            return Ok(None);
        }
    }
    let Ok(directory) = root.open() else {
        return Ok(None);
    };
    if !validate(root, &directory, relative, &row) {
        return Ok(None);
    }
    let mut hit = if let Some((index, span)) = anchor {
        let body = row.text(15);
        let Some(chunk) = body.get(span.start..span.end) else {
            return Ok(None);
        };
        enriched_hit(&row, root, relative, chunk, None, index, span.anchor)
    } else {
        let body = row.text(11);
        let extent = if space == Space::Text {
            Some((row.int(21) as usize, row.int(22) as usize)).filter(|&(start, end)| {
                start < end && body.is_char_boundary(start) && body.is_char_boundary(end)
            })
        } else {
            None
        };
        let mut hit = to_hit(&row, root, relative, &body, extent);
        if space == Space::Clip {
            hit.locations.push(ipc::Location {
                kind: if hit.kind == "video" {
                    "media"
                } else {
                    "image"
                }
                .into(),
                ..ipc::Location::default()
            });
        } else {
            hit.match_start = 0;
            hit.match_end = 0;
        }
        hit
    };
    hit.id = format!("v.{key}");
    hit.evidence = if space == Space::Clip {
        "visual_similarity"
    } else {
        "text_similarity"
    }
    .into();
    dependency(
        &mut hit,
        root,
        &directory,
        relative,
        roots
            .iter()
            .copied()
            .filter(|other| req.root.is_empty() || other.id == req.root),
    );
    if req.op == ipc::RESOLVE {
        hit.snippet.clear();
        hit.match_start = 0;
        hit.match_end = 0;
    }
    Ok(Some(hit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_fold_maps_back_to_source_bytes() {
        assert_eq!(find_text("pré İfin", "i\u{307}f", true), Some((5, 8)));
        assert_eq!(find_text("GPU:0", "gpu:0", false), None);
    }

    #[test]
    fn regex_matches_unicode_and_rejects_unsupported_backtracking() {
        assert!(bounded_regex(r"(a)\1", false).is_err());
        let ordinary = bounded_regex(r"\bfp(16|32)\b", false).unwrap();
        let hit = ordinary.find("at fp16").unwrap();
        assert_eq!((hit.start(), hit.end()), (3, 7));
        assert!(bounded_regex("CAFÉ", true).unwrap().is_match("café"));
    }
}

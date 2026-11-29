use crate::{
    catalog::{self, Root},
    ipc::{self, Hit, Location, Request, Response},
    linux,
    search::{Failure, Result},
    service::RequestBudget,
    sqlite::{
        self, Db,
        Value::{Blob, Int, Text},
    },
    worker,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    ffi::OsStr,
    fs::File,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS repositories(
    id INTEGER PRIMARY KEY AUTOINCREMENT, root TEXT NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    path BLOB NOT NULL, seen INTEGER NOT NULL, refreshed INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'queued', UNIQUE(root,path)
);
CREATE TABLE IF NOT EXISTS history(
    repo INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    oid TEXT NOT NULL, time INTEGER NOT NULL, message TEXT NOT NULL, parents TEXT NOT NULL,
    paths TEXT NOT NULL, refs TEXT NOT NULL, PRIMARY KEY(repo,oid)
) WITHOUT ROWID;
";

pub(crate) const COMMIT_LIMIT: usize = 2000;
const REPO_LIMIT: i64 = 64;
const OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const POLL: i64 = 30;

#[derive(Deserialize, Serialize)]
struct Commit {
    oid: String,
    time: i64,
    #[serde(default)]
    author_time: Option<i64>,
    message: String,
    parents: Vec<String>,
    paths: Vec<String>,
    refs: Vec<String>,
}
#[derive(Deserialize, Serialize)]
struct History {
    commits: Vec<Commit>,
    partial: bool,
}

pub(crate) fn discover(db: &Db, root: &Root, path: &Path, generation: i64) -> sqlite::Result<()> {
    db.run(
        "INSERT INTO repositories(root,path,seen)
        SELECT ?1,?2,?3 WHERE EXISTS(SELECT 1 FROM repositories WHERE root=?1 AND path=?2)
        OR (SELECT count(*) FROM repositories) <?4
        ON CONFLICT(root,path) DO UPDATE SET seen=excluded.seen,refreshed=0",
        &[
            Text(&root.id),
            Blob(path.as_os_str().as_bytes()),
            Int(generation),
            Int(REPO_LIMIT),
        ],
    )
}

#[derive(Clone, Debug)]
pub(crate) struct Grant {
    pub path: PathBuf,
    pub dev: i64,
    pub ino: i64,
    pub birth: i64,
}

impl Grant {
    fn open(&self) -> Option<File> {
        let dir = linux::open_root(&self.path).ok()?;
        let meta = dir.metadata().ok()?;
        (meta.dev() as i64 == self.dev
            && meta.ino() as i64 == self.ino
            && (self.birth == 0 || linux::birth(&dir) == self.birth))
            .then_some(dir)
    }
}

pub(crate) fn set_grant(db: &Db, root: &Root, path: &Path) -> Result<()> {
    let invalid = |_| {
        Failure(
            "invalid_request",
            "Git metadata grant must name a readable local directory",
        )
    };
    let grant = if path.as_os_str().is_empty() {
        None
    } else {
        if !path.is_absolute()
            || !path.file_name().is_some_and(|name| name == ".git")
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(Failure(
                "invalid_request",
                "approve a specific .git metadata directory",
            ));
        }
        let fd = linux::open_root(path).map_err(invalid)?;
        let meta = fd.metadata().map_err(invalid)?;
        Some((meta.dev() as i64, meta.ino() as i64, linux::birth(&fd)))
    };
    let (dev, ino, birth) = grant.unwrap_or_default();
    db.transaction(|| {
        db.run(
            "UPDATE roots SET git_path=?2,git_dev=?3,git_ino=?4,git_birth=?5 WHERE id=?1",
            &[
                Text(&root.id),
                Blob(path.as_os_str().as_bytes()),
                Int(dev),
                Int(ino),
                Int(birth),
            ],
        )?;
        db.run(
            "DELETE FROM history WHERE repo IN (SELECT id FROM repositories WHERE root=?1)",
            &[Text(&root.id)],
        )?;
        db.run(
            "UPDATE repositories SET refreshed=0,state='queued' WHERE root=?1",
            &[Text(&root.id)],
        )?;
        db.exec("UPDATE settings SET value=value+1 WHERE key='policy_generation'")
    })?;
    Ok(())
}

pub(crate) fn set_history_limit(db: &Db, root: &Root, limit: usize) -> Result<()> {
    if !(1..=COMMIT_LIMIT).contains(&limit) {
        return Err(Failure(
            "invalid_request",
            "Git history limit must be between 1 and 2000",
        ));
    }
    db.transaction(|| {
        db.run(
            "UPDATE roots SET git_history_limit=?2 WHERE id=?1",
            &[Text(&root.id), Int(limit as i64)],
        )?;
        db.run(
            "UPDATE repositories SET refreshed=0 WHERE root=?1",
            &[Text(&root.id)],
        )
    })?;
    Ok(())
}

struct GitDir {
    path: PathBuf,
    primary: File,
    common: Option<File>,
}

fn normalize(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut result = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => result.push(part),
            Component::ParentDir if result.pop() => {}
            _ => return None,
        }
    }
    Some(result)
}

fn git_dir(root: &Root, relative: &Path) -> Option<GitDir> {
    let directory = root.open().ok()?;
    if !relative.as_os_str().is_empty()
        && !crate::policy::path_allowed_as(&directory, relative, true).ok()?
    {
        return None;
    }
    let path = relative.join(".git");
    if let Ok(primary) = linux::open_beneath(&directory, &path, true) {
        return Some(GitDir {
            path: root.path.join(path),
            primary,
            common: None,
        });
    }
    let grant = root.git_metadata.as_ref()?;
    let common = grant.open()?;
    let marker = linux::open_beneath(&directory, &path, false).ok()?;
    let bytes = linux::read_bounded(&marker, 4096).ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let gitdir = bytes.strip_prefix(b"gitdir: ")?;
    let gitdir = gitdir.strip_suffix(b"\n").unwrap_or(gitdir);
    let absolute = normalize(&root.path.join(relative).join(linux::path(gitdir)))?;
    let target = absolute.strip_prefix(&grant.path).ok()?;
    if !target.starts_with("worktrees") || target.components().count() != 2 {
        return None;
    }
    let primary = linux::open_beneath(&common, target, true).ok()?;
    let commondir = linux::open_beneath(&primary, Path::new("commondir"), false).ok()?;
    let common_path = linux::read_bounded(&commondir, 4096).ok()?;
    if common_path.len() > 4096
        || normalize(&absolute.join(linux::path(
            common_path.strip_suffix(b"\n").unwrap_or(&common_path),
        )))? != grant.path
    {
        return None;
    }
    Some(GitDir {
        path: absolute,
        primary,
        common: Some(common),
    })
}

pub(crate) fn approved_metadata(
    root: &Root,
    relative: &Path,
) -> Option<(PathBuf, PathBuf, String)> {
    use std::os::unix::fs::MetadataExt;
    let git = git_dir(root, relative)?;
    let common = git.common.as_ref().unwrap_or(&git.primary);
    let meta = common.metadata().ok()?;
    let identity =
        blake3::hash(format!("{}:{}:{}", meta.dev(), meta.ino(), linux::birth(common)).as_bytes())
            .to_hex()
            .to_string();
    let path = if git.common.is_some() {
        root.git_metadata.as_ref()?.path.clone()
    } else {
        git.path.clone()
    };
    Some((git.path, path, identity))
}

type Completed = (i64, Root, PathBuf, Option<History>);
type Worker = (mpsc::Receiver<Completed>, Arc<AtomicBool>, String);

#[derive(Default)]
pub(crate) struct Indexer {
    active: Option<Worker>,
}

impl Indexer {
    pub fn busy(&self) -> bool {
        self.active.is_some()
    }

    pub fn step(&mut self, db: &Db, roots: &[Root]) -> sqlite::Result<bool> {
        if let Some((receive, token, root)) = &self.active {
            if !roots
                .iter()
                .any(|r| r.id == *root && r.coverage != "revoked")
            {
                token.store(true, Ordering::Relaxed);
            }
            match receive.try_recv() {
                Ok((id, root, relative, history)) => {
                    self.active = None;
                    let current = roots
                        .iter()
                        .find(|r| {
                            r.id == root.id
                                && r.coverage != "revoked"
                                && r.git_history_limit == root.git_history_limit
                        })
                        .and_then(|r| git_dir(r, &relative))
                        .is_some_and(|dir| {
                            git_dir(&root, &relative).is_some_and(|old| old.path == dir.path)
                        });
                    if current {
                        persist(db, id, history)?;
                    }
                    return Ok(true);
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(false),
                Err(mpsc::TryRecvError::Disconnected) => self.active = None,
            }
        }
        let mut row = db.prepare(
            "SELECT g.id,g.root,g.path FROM repositories g JOIN roots r ON r.id=g.root
            JOIN jobs j ON j.root=r.id WHERE r.coverage!='revoked' AND j.state='succeeded'
            AND g.seen=r.scan_gen AND g.refreshed<=?1 ORDER BY g.refreshed,g.id LIMIT 1",
        )?;
        row.bind(&[Int(catalog::now() - POLL)])?;
        if !row.next()? {
            return Ok(false);
        }
        let id = row.int(0);
        let root_id = row.text(1);
        let relative = linux::path(row.blob(2)).to_owned();
        drop(row);
        let Some(root) = roots.iter().find(|r| r.id == root_id).cloned() else {
            return Ok(false);
        };
        let Some(directory) = git_dir(&root, &relative) else {
            persist(db, id, None)?;
            return Ok(false);
        };
        let (send, receive) = mpsc::sync_channel(1);
        let token = Arc::new(AtomicBool::new(false));
        let cancelled = token.clone();
        std::thread::Builder::new()
            .name("atlas-git".into())
            .spawn(move || {
                let data = (|| {
                    let program = std::env::current_exe().ok()?;
                    let scope = linux::fd_path(&directory.primary);
                    let limit = root.git_history_limit.to_string();
                    let common = directory.common.as_ref().map(linux::fd_path);
                    let stdin = worker::buffer(&[]).ok()?;
                    let bytes = worker::run_scoped(
                        &program,
                        [
                            OsStr::new("--git-worker"),
                            directory.path.as_os_str(),
                            OsStr::new(&limit),
                        ],
                        stdin,
                        OUTPUT_LIMIT,
                        Duration::from_secs(12),
                        || cancelled.load(Ordering::Relaxed),
                        [Some(&scope), common.as_deref()],
                    )
                    .ok()?;
                    let original = directory.primary.metadata().ok()?;
                    let current = git_dir(&root, &relative)?.primary.metadata().ok()?;
                    if linux::Stamp::from(original) != linux::Stamp::from(current) {
                        return None;
                    }
                    serde_json::from_slice(&bytes).ok()
                })();
                let _ = send.send((id, root, relative, data));
            })
            .map_err(|_| sqlite::Error(10))?;
        self.active = Some((receive, token, root_id));
        Ok(true)
    }
}

fn persist(db: &Db, id: i64, history: Option<History>) -> sqlite::Result<()> {
    db.transaction(|| {
        let state =
            history.as_ref().map_or(
                "unavailable",
                |h| if h.partial { "partial" } else { "indexed" },
            );
        db.run(
            "UPDATE repositories SET refreshed=?2,state=?3 WHERE id=?1",
            &[Int(id), Int(catalog::now()), Text(state)],
        )?;
        db.run("DELETE FROM history WHERE repo=?1", &[Int(id)])?;
        if let Some(history) = history {
            let mut insert =
                db.prepare("INSERT INTO history VALUES(?1,?2,?3,?4,?5,?6,?7,nullif(?8,0))")?;
            for commit in history.commits {
                insert.run(&[
                    Int(id),
                    Text(&commit.oid),
                    Int(commit.time),
                    Text(&commit.message),
                    Text(&commit.parents.join(" ")),
                    Text(&commit.paths.join("\n")),
                    Text(&commit.refs.join("\n")),
                    Int(commit.author_time.unwrap_or_default()),
                ])?;
            }
        }
        Ok(())
    })
}

/// Entry point for the restricted subprocess. The daemon supplies the validated
/// metadata directory and runs this process inside a filesystem and network sandbox.
pub fn worker_main(path: &Path, limit: usize) -> std::io::Result<()> {
    let limit = limit.clamp(1, COMMIT_LIMIT);
    let repository = gix::open_opts(path, gix::open::Options::isolated().open_path_as_is(true))
        .map_err(std::io::Error::other)?;
    let mut queue = VecDeque::new();
    let mut refs = std::collections::HashMap::<gix::ObjectId, Vec<String>>::new();
    if let Ok(id) = repository.head_id() {
        queue.push_back(id.detach());
        refs.entry(id.detach()).or_default().push("HEAD".into());
    }
    if let Ok(platform) = repository.references() {
        if let Ok(branches) = platform.local_branches() {
            for reference in branches.take(128).flatten() {
                if let Some(id) = reference.try_id() {
                    queue.push_back(id.detach());
                    refs.entry(id.detach())
                        .or_default()
                        .push(reference.name().as_bstr().to_string());
                }
            }
        }
    }
    let mut visited = HashSet::new();
    let mut result = History {
        commits: Vec::new(),
        partial: false,
    };
    let mut size = 0;
    while let Some(id) = queue.pop_front() {
        if !visited.insert(id) {
            continue;
        }
        if result.commits.len() >= limit {
            result.partial = true;
            break;
        }
        let Ok(commit) = repository.find_commit(id) else {
            result.partial = true;
            continue;
        };
        let message = commit.message_raw_sloppy().to_string();
        let message = message[..message.floor_char_boundary(768)].to_owned();
        let parents: Vec<_> = commit.parent_ids().take(8).map(|id| id.detach()).collect();
        queue.extend(parents.iter().copied());
        let mut paths = Vec::new();
        if let Ok(current) = commit.tree() {
            let before = parents
                .first()
                .and_then(|parent| repository.find_commit(*parent).ok())
                .and_then(|old| old.tree().ok())
                .unwrap_or_else(|| repository.empty_tree());
            let (changed, partial) = changed_paths(&repository, before, current);
            paths = changed;
            result.partial |= partial;
        }
        size += message.len() + paths.iter().map(String::len).sum::<usize>() + 512;
        if size > 780_000 {
            result.partial = true;
            break;
        }
        result.commits.push(Commit {
            oid: id.to_string(),
            time: commit.time().map_or(0, |t| t.seconds),
            author_time: commit
                .author()
                .ok()
                .and_then(|a| a.time().ok())
                .map(|time| time.seconds),
            message,
            parents: parents.iter().map(ToString::to_string).collect(),
            paths,
            refs: refs.remove(&id).unwrap_or_default(),
        });
    }
    serde_json::to_writer(std::io::stdout().lock(), &result).map_err(std::io::Error::other)
}

fn changed_paths<'repo>(
    repo: &'repo gix::Repository,
    before: gix::Tree<'repo>,
    after: gix::Tree<'repo>,
) -> (Vec<String>, bool) {
    use std::collections::{BTreeMap, BTreeSet};
    let mut queue = VecDeque::from([(String::new(), Some(before), Some(after))]);
    let mut paths = Vec::new();
    let mut partial = false;
    let read = |tree: Option<gix::Tree<'repo>>| {
        let mut entries = BTreeMap::new();
        let mut truncated = false;
        if let Some(tree) = tree {
            for (index, entry) in tree.iter().enumerate() {
                if index >= 512 {
                    truncated = true;
                    break;
                }
                if let Ok(entry) = entry {
                    entries.insert(
                        entry.filename().to_string(),
                        (entry.object_id(), entry.mode()),
                    );
                }
            }
        }
        (entries, truncated)
    };
    let mut directories = 0;
    while let Some((prefix, left, right)) = queue.pop_front() {
        if left
            .as_ref()
            .zip(right.as_ref())
            .is_some_and(|(a, b)| a.id == b.id)
        {
            continue;
        }
        directories += 1;
        if directories > 128 {
            return (paths, true);
        }
        let (left, left_partial) = read(left);
        let (right, right_partial) = read(right);
        partial |= left_partial || right_partial;
        for name in left.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
            let a = left.get(name);
            let b = right.get(name);
            if a == b
                || name.contains(['\n', '\r', '/'])
                || crate::policy::protected(OsStr::new(name))
            {
                continue;
            }
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if path.len() > 256 {
                partial = true;
                continue;
            }
            let tree = |entry: Option<&(gix::ObjectId, gix::objs::tree::EntryMode)>| {
                let (id, mode) = entry?;
                mode.is_tree().then(|| repo.find_tree(*id).ok()).flatten()
            };
            let older = tree(a);
            let newer = tree(b);
            if older.is_some() || newer.is_some() {
                queue.push_back((path, older, newer));
            } else {
                paths.push(path);
                if paths.len() >= 24 {
                    return (paths, true);
                }
            }
        }
    }
    (paths, partial)
}

pub(crate) fn search(
    db: &Db,
    repository: Option<&str>,
    request: &Request,
    terms: &[String],
    budget: &RequestBudget,
) -> Result<Response> {
    let roots = catalog::roots(db)?;
    let mut rows = db.prepare(
        "SELECT g.id,g.root,g.path,g.state,h.oid,h.message,h.parents,h.paths,h.refs
        FROM history h JOIN repositories g ON g.id=h.repo JOIN roots r ON r.id=g.root
        WHERE r.coverage!='revoked' AND (?1='' OR r.id=?1) AND (?2='' OR r.workspace=?2)
        ORDER BY h.time DESC,g.id,h.oid",
    )?;
    rows.bind(&[Text(&request.root), Text(&request.workspace)])?;
    let terms: Vec<_> = terms.iter().map(|s| s.to_lowercase()).collect();
    let mut response = Response::default();
    let limit = if request.limit == 0 {
        20
    } else {
        request.limit
    };
    let mut valid = std::collections::HashMap::new();
    while rows.next()? {
        if budget.expired() {
            return Err(Failure("deadline_exceeded", "Git query interrupted"));
        }
        let root_id = rows.text(1);
        let Some(root) = roots.iter().find(|r| r.id == root_id) else {
            continue;
        };
        let merged = (4..=8)
            .map(|i| rows.text(i))
            .collect::<Vec<_>>()
            .join("\n")
            .to_lowercase();
        if terms.iter().any(|t| !merged.contains(t)) {
            continue;
        }
        let relative = linux::path(rows.blob(2));
        if repository.is_some_and(|p| {
            !(p == "." && relative.as_os_str().is_empty()) && relative != std::path::Path::new(p)
        }) {
            continue;
        }
        if !*valid
            .entry(rows.int(0))
            .or_insert_with(|| git_dir(root, relative).is_some())
        {
            continue;
        }
        if response.hits.len() >= limit as usize {
            response.partial = true;
            break;
        }
        let entry = hit(&rows, root, relative, false);
        response.partial |= entry.state != "indexed";
        response.hits.push(entry);
    }
    Ok(response)
}

pub(crate) fn get_hit(db: &Db, request: &Request) -> Result<Response> {
    let stale = || Failure("stale_revision", "Git result is no longer available");
    let (repo, oid) = request
        .hit
        .strip_prefix("g.")
        .and_then(|id| id.split_once('.'))
        .ok_or_else(stale)?;
    let repo = repo.parse::<i64>().map_err(|_| stale())?;
    let roots = catalog::roots(db)?;
    let mut rows = db.prepare(
        "SELECT g.id,g.root,g.path,g.state,h.oid,h.message,h.parents,h.paths,h.refs
        FROM history h JOIN repositories g ON g.id=h.repo JOIN roots r ON r.id=g.root
        WHERE r.coverage!='revoked' AND h.repo=?1 AND h.oid=?2
        AND (?3='' OR r.id=?3) AND (?4='' OR r.workspace=?4)",
    )?;
    rows.bind(&[
        Int(repo),
        Text(oid),
        Text(&request.root),
        Text(&request.workspace),
    ])?;
    if !rows.next()? {
        return Err(stale());
    }
    let root_id = rows.text(1);
    let root = roots.iter().find(|r| r.id == root_id).ok_or_else(stale)?;
    let relative = linux::path(rows.blob(2));
    git_dir(root, relative).ok_or_else(stale)?;
    let result = hit(&rows, root, relative, request.op == ipc::RESOLVE);
    drop(rows);
    if db.scalar(
        "SELECT EXISTS(SELECT 1 FROM roots WHERE id=?1 AND coverage!='revoked')",
        &[Text(&root_id)],
    )? == 0
    {
        return Err(stale());
    }
    Ok(Response {
        hits: vec![result],
        ..Response::default()
    })
}

fn hit(row: &sqlite::Stmt<'_>, root: &Root, relative: &Path, resolve: bool) -> Hit {
    let oid = row.text(4);
    let preview = format!(
        "{}\n\nRefs  {}\nParents  {}\n\n{}",
        row.text(5),
        row.text(8),
        row.text(6),
        row.text(7)
    );
    Hit {
        id: format!("g.{}.{oid}", row.int(0)),
        root: root.id.clone(),
        workspace: root.workspace.clone(),
        path: root.path.join(relative).as_os_str().as_bytes().to_vec(),
        kind: "git".into(),
        state: row.text(3),
        snippet: if resolve {
            String::new()
        } else {
            preview[..preview.floor_char_boundary(2048)].to_owned()
        },
        locations: vec![Location {
            kind: "git_commit".into(),
            oid,
            ..Location::default()
        }],
        ..Hit::default()
    }
}

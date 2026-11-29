use super::{compose, editor, repository, runs, store, terminal};
use crate::{catalog, ipc::Locations, sqlite::Db};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read},
};

pub(super) const KIND: &str = "snapshot";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    pub schema: u32,
    pub id: String,
    pub root: String,
    pub label: String,
    pub created_utc_ms: i64,
    pub cwd: String,
    #[serde(default)]
    pub repository: Option<repository::Revision>,
    #[serde(default)]
    pub environment: Vec<Environment>,
    #[serde(default)]
    pub editor: Option<editor::Layout>,
    #[serde(default)]
    pub terminal: Option<terminal::Layout>,
    #[serde(default)]
    pub compose: Option<compose::Snapshot>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Environment {
    path: String,
    digest: String,
}

const REFERENCE_NAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "uv.lock",
    "poetry.lock",
    "pixi.lock",
    "requirements.txt",
    "pyproject.toml",
    "go.sum",
];

fn label(value: &str) -> bool {
    !value.is_empty() && value.len() <= 120 && !value.chars().any(char::is_control)
}

impl Snapshot {
    pub(super) fn validate(&mut self, dir: &File) -> io::Result<()> {
        if self.schema > 1 || !label(&self.label) || self.environment.len() > 48 {
            return Err(store::error("unsupported snapshot schema or field bounds"));
        }
        // Version 0 used an empty string for the root directory.
        if self.schema == 0 && self.cwd.is_empty() {
            self.cwd = ".".into();
        }
        self.schema = 1;
        store::allowed(dir, &self.cwd, true)?;
        for reference in &self.environment {
            store::allowed(dir, &reference.path, false)?;
            if reference.digest.len() != 64
                || !reference
                    .digest
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
                || !REFERENCE_NAMES.contains(&reference.path.rsplit('/').next().unwrap_or_default())
            {
                return Err(store::error("invalid snapshot environment reference"));
            }
        }
        if let Some(repo) = &self.repository {
            store::allowed(dir, &repo.worktree, true)?;
            if repo.common_id.len() != 64
                || !repo.common_id.bytes().all(|byte| byte.is_ascii_hexdigit())
                || !repository::valid_oid(&repo.oid)
                || repo.branch.as_ref().is_some_and(|branch| {
                    branch.len() > 255 || branch.chars().any(char::is_control)
                })
            {
                return Err(store::error("invalid snapshot repository evidence"));
            }
        }
        if let Some(editor) = &self.editor {
            editor.validate(dir)?;
        }
        if let Some(terminal) = &self.terminal {
            terminal.validate(dir)?;
        }
        if let Some(compose) = &self.compose {
            compose.validate(dir)?;
        }
        Ok(())
    }

    fn save(&self, db: &Db) -> io::Result<()> {
        store::insert(db, KIND, &self.root, &self.id, self)
    }

    pub fn load(locations: &Locations, db: &Db, id: &str) -> io::Result<Self> {
        let mut snapshot: Self = store::get(db, KIND, id)?;
        let dir = store::root(locations, &snapshot.root)?.open()?;
        snapshot.validate(&dir)?;
        Ok(snapshot)
    }
}

pub(super) fn recover(
    locations: &Locations,
    root: &str,
    id: &str,
    mut snapshot: Snapshot,
) -> io::Result<Snapshot> {
    let enrolled = store::root(locations, root)?;
    let dir = enrolled.open()?;
    snapshot.validate(&dir)?;
    if let Some(saved) = &mut snapshot.repository {
        let local = repository::Repository::find(&enrolled, &saved.worktree)?.revision()?;
        if local.worktree != saved.worktree {
            return Err(store::error(
                "recovered Git workspace does not match the mapped folder",
            ));
        }
        saved.common_id = local.common_id;
        repository::verify_commit(&enrolled, saved)?;
    }
    snapshot.root = root.into();
    snapshot.id = id.into();
    let db = store::open(locations)?;
    let data = serde_json::to_vec(&snapshot)?;
    db.transaction(|| {
        let existing = db.scalar(
            "SELECT count(*) FROM records WHERE id=? AND root=? AND kind=?",
            &[
                crate::sqlite::Value::Text(id),
                crate::sqlite::Value::Text(root),
                crate::sqlite::Value::Text(KIND),
            ],
        )?;
        if existing == 0 {
            store::insert_row(&db, KIND, root, id, &data)?;
        }
        Ok(())
    })?;
    Snapshot::load(locations, &db, id)
}

fn capture(locations: &Locations, db: &Db, root: &str, label: &str, cwd: &str) -> io::Result<()> {
    let enrolled = store::root(locations, root)?;
    let dir = enrolled.open()?;
    store::file(&dir, cwd, true)?;
    let repository = repository::Repository::find(&enrolled, cwd)
        .and_then(|repo| repo.revision())
        .ok();
    let environment = REFERENCE_NAMES
        .iter()
        .filter_map(|name| {
            let path = if cwd == "." {
                (*name).to_owned()
            } else {
                format!("{cwd}/{name}")
            };
            let digest = runs::version(&dir, &path).ok()?.digest;
            Some(Environment { path, digest })
        })
        .collect();
    let mut snapshot = Snapshot {
        schema: 1,
        id: catalog::random_id()?,
        root: root.into(),
        label: label.into(),
        created_utc_ms: store::timestamp(),
        cwd: cwd.into(),
        repository,
        environment,
        editor: None,
        terminal: None,
        compose: None,
    };
    snapshot.validate(&dir)?;
    snapshot.save(db)?;
    store::print(&snapshot)
}

fn import(locations: &Locations, db: &Db, root: &str) -> io::Result<()> {
    let dir = store::root(locations, root)?.open()?;
    let mut bytes = Vec::new();
    io::stdin().take(256 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 256 * 1024 {
        return Err(store::error("snapshot import exceeds its size limit"));
    }
    let mut snapshot: Snapshot = serde_json::from_slice(&bytes)?;
    snapshot.validate(&dir)?;
    snapshot.id = catalog::random_id()?;
    snapshot.root = root.into();
    snapshot.created_utc_ms = store::timestamp();
    snapshot.save(db)?;
    store::print(&snapshot)
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let values = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid workspace argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let db = store::open(locations)?;
    match values.as_slice() {
        ["capture", root, label] => capture(locations, &db, root, label, "."),
        ["capture", root, label, cwd] => capture(locations, &db, root, label, cwd),
        ["preflight-git", id, fresh @ ..] if fresh.len() <= 1 => {
            let snapshot = Snapshot::load(locations, &db, id)?;
            let root = store::root(locations, &snapshot.root)?;
            let revision = snapshot.repository.ok_or_else(|| store::error("snapshot has no Git evidence"))?;
            store::print(&repository::preflight(&root, &revision, fresh.first().copied())?)
        }
        ["attach-compose", id, file, project, services @ ..] => {
            let mut snapshot = Snapshot::load(locations, &db, id)?;
            snapshot.compose = Some(compose::Snapshot::capture(
                &store::root(locations, &snapshot.root)?, file, project, services)?);
            snapshot.id = catalog::random_id()?;
            snapshot.created_utc_ms = store::timestamp();
            snapshot.save(&db)?;
            store::print(&snapshot)
        }
        ["attach-tmux", id, session] => {
            let mut snapshot = Snapshot::load(locations, &db, id)?;
            snapshot.terminal = Some(terminal::Layout::capture(&store::root(locations, &snapshot.root)?, session)?);
            snapshot.id = catalog::random_id()?;
            snapshot.created_utc_ms = store::timestamp();
            snapshot.save(&db)?;
            store::print(&snapshot)
        }
        ["attach-editor", id] => {
            let mut snapshot = Snapshot::load(locations, &db, id)?;
            let mut bytes = Vec::new();
            io::stdin().take(64 * 1024 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > 64 * 1024 { return Err(store::error("editor layout exceeds size limit")); }
            snapshot.editor = Some(serde_json::from_slice(&bytes)?);
            snapshot.validate(&store::root(locations, &snapshot.root)?.open()?)?;
            snapshot.id = catalog::random_id()?;
            snapshot.created_utc_ms = store::timestamp();
            snapshot.save(&db)?;
            store::print(&snapshot)
        }
        ["inspect" | "export", id] => store::print(&Snapshot::load(locations, &db, id)?),
        ["list", root] => {
            let dir = store::root(locations, root)?.open()?;
            let mut snapshots = store::list::<Snapshot>(&db, KIND, root, 60)?;
            let mut result = Vec::new();
            for snapshot in &mut snapshots {
                if snapshot.validate(&dir).is_ok() { result.push(snapshot); }
            }
            store::print(&result)
        }
        ["import", root] => import(locations, &db, root),
        ["duplicate" | "rename", id, next] if label(next) => {
            let mut snapshot = Snapshot::load(locations, &db, id)?;
            // Labels are mutable presentation metadata; captured adapter content stays immutable.
            if values[0] == "rename" {
                snapshot.label = (*next).into();
                store::replace(&db, KIND, id, &snapshot)?;
            } else {
                snapshot.id = catalog::random_id()?;
                snapshot.created_utc_ms = store::timestamp();
                snapshot.label = (*next).into();
                snapshot.save(&db)?;
            }
            store::print(&snapshot)
        }
        _ => Err(store::error("usage: devatlas workspace capture ROOT LABEL [CWD] | list ROOT | inspect|export ID | import ROOT | rename|duplicate ID LABEL")),
    }
}

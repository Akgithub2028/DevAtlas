use super::{
    repository::{self, Checkout, Repository},
    store, tools,
    workspace::Snapshot,
};
use crate::{catalog, ipc::Locations, sqlite::Db};
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, io, os::unix::fs::MetadataExt};

const KIND: &str = "restore";
const TTL_MS: i64 = 15 * 60 * 1000;

#[derive(Deserialize, Serialize)]
struct Plan {
    schema: u32,
    id: String,
    root: String,
    snapshot: String,
    snapshot_digest: String,
    expires_utc_ms: i64,
    checkout: Option<Checkout>,
    conflict: Option<String>,
    #[serde(default)]
    editor: bool,
    #[serde(default)]
    terminal: bool,
    #[serde(default)]
    compose: Option<super::compose::Snapshot>,
}

#[derive(Deserialize, Serialize)]
struct Restore {
    plan: Plan,
    hash: String,
    journal: Journal,
}

#[derive(Deserialize, Serialize)]
struct Journal {
    state: State,
    created_identity: Option<(u64, u64)>,
    updated_utc_ms: i64,
    #[serde(default)]
    editor: Option<State>,
    #[serde(default)]
    terminal: Option<State>,
    #[serde(default)]
    services: Option<State>,
}

#[derive(Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Planned,
    Started,
    Success,
    Conflict,
    NeedsReview,
    RolledBack,
}

fn digest(value: &impl Serialize) -> io::Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(value)?)
        .to_hex()
        .to_string())
}

fn preview(
    locations: &Locations,
    db: &Db,
    id: &str,
    fresh: Option<&str>,
    editor: bool,
    terminal: bool,
    compose: bool,
) -> io::Result<()> {
    let snapshot = Snapshot::load(locations, db, id)?;
    let root = store::root(locations, &snapshot.root)?;
    let preflight = snapshot
        .repository
        .as_ref()
        .ok_or_else(|| store::error("snapshot has no Git revision"))
        .and_then(|saved| repository::preflight(&root, saved, fresh));
    let preflight = preflight.and_then(|checkout| {
        if editor {
            snapshot
                .editor
                .as_ref()
                .ok_or_else(|| store::error("snapshot has no editor layout"))?
                .preflight(&root, &checkout)?;
        }
        if terminal {
            snapshot
                .terminal
                .as_ref()
                .ok_or_else(|| store::error("snapshot has no tmux layout"))?
                .preflight(&root, &checkout)?;
        }
        if compose {
            snapshot
                .compose
                .as_ref()
                .ok_or_else(|| store::error("snapshot has no Compose configuration"))?
                .preflight(&root, &checkout)?;
        }
        Ok(checkout)
    });
    let (checkout, conflict) = match preflight {
        Ok(checkout) => (Some(checkout), None),
        Err(err) => (None, Some(err.to_string())),
    };
    let plan = Plan {
        schema: 1,
        id: catalog::random_id()?,
        root: snapshot.root.clone(),
        snapshot: id.into(),
        snapshot_digest: digest(&snapshot)?,
        expires_utc_ms: store::timestamp() + TTL_MS,
        checkout,
        conflict,
        editor,
        terminal,
        compose: if compose {
            snapshot.compose.clone()
        } else {
            None
        },
    };
    let restore = Restore {
        hash: digest(&plan)?,
        plan,
        journal: Journal {
            state: State::Planned,
            created_identity: None,
            updated_utc_ms: store::timestamp(),
            editor: editor.then_some(State::Planned),
            terminal: terminal.then_some(State::Planned),
            services: compose.then_some(State::Planned),
        },
    };
    store::insert(db, KIND, &root.id, &restore.plan.id, &restore)?;
    store::print(&restore)
}

fn transition(db: &Db, restore: &mut Restore, state: State) -> io::Result<()> {
    restore.journal.state = state;
    restore.journal.updated_utc_ms = store::timestamp();
    store::replace(db, KIND, &restore.plan.id, restore)
}

fn apply(
    locations: &Locations,
    db: &Db,
    id: &str,
    approval: &str,
    services: bool,
) -> io::Result<()> {
    let _lease = store::lock(&locations.state.join("restore.lock"))?;
    let mut restore: Restore = store::get(db, KIND, id)?;
    if restore.hash != approval
        || digest(&restore.plan)? != approval
        || restore.plan.id != id
        || restore.plan.schema != 1
    {
        return Err(store::error(
            "approval must match the reviewed restore plan",
        ));
    }
    if restore.plan.compose.is_some() != services {
        return Err(store::error(
            "approval must separately acknowledge the reviewed service starts",
        ));
    }
    let snapshot = Snapshot::load(locations, db, &restore.plan.snapshot)?;
    let root = store::root(locations, &restore.plan.root)?;
    let directory = root.open()?;
    match restore.journal.state {
        State::RolledBack => return store::print(&restore),
        State::Success if !pending_adapters(&restore.journal) => return store::print(&restore),
        State::NeedsReview => {
            return Err(store::error(
                "interrupted restore requires ownership review",
            ))
        }
        _ => {}
    }
    if restore.plan.expires_utc_ms < store::timestamp()
        || digest(&snapshot)? != restore.plan.snapshot_digest
    {
        return Err(store::error("restore plan expired or snapshot changed"));
    }
    let saved = snapshot
        .repository
        .as_ref()
        .ok_or_else(|| store::error("snapshot Git state is unavailable"))?;
    let checkout = restore
        .plan
        .checkout
        .clone()
        .ok_or_else(|| store::error("restore preview has a blocking conflict"))?;
    if restore.journal.state != State::Success {
        if restore.journal.state == State::Started
            && !checkout.reuse
            && std::fs::symlink_metadata(root.path.join(&checkout.destination)).is_ok()
        {
            transition(db, &mut restore, State::NeedsReview)?;
            return Err(store::error(
                "a worktree may have been created before the restore was interrupted",
            ));
        }
        let fresh = (!checkout.reuse).then_some(checkout.destination.as_str());
        if repository::preflight(&root, saved, fresh).as_ref().ok() != Some(&checkout) {
            transition(db, &mut restore, State::Conflict)?;
            return Err(store::error(
                "worktree or destination changed after preview",
            ));
        }
        transition(db, &mut restore, State::Started)?;
        if !checkout.reuse {
            let repository = Repository::find(&root, &saved.worktree)?;
            repository.config_safe()?;
            let target = root.path.join(&checkout.destination);
            let output = tools::bounded(
                repository
                    .command()
                    .args(["worktree", "add", "--detach", "--"])
                    .arg(&target)
                    .arg(&checkout.desired_oid),
                25,
                32 * 1024,
            );
            if !output.is_ok_and(|output| output.status.success()) {
                transition(db, &mut restore, State::NeedsReview)?;
                return Err(store::error(
                    "Git worktree creation failed and may need review",
                ));
            }
            let metadata = store::file(&directory, &checkout.destination, true)?.metadata()?;
            restore.journal.created_identity = Some((metadata.dev(), metadata.ino()));
        }
        transition(db, &mut restore, State::Success)?;
    } else if checkout.reuse {
        if repository::preflight(&root, saved, None).as_ref().ok() != Some(&checkout) {
            return Err(store::error(
                "saved worktree changed after the first restore step",
            ));
        }
    } else {
        let metadata = store::file(&directory, &checkout.destination, true)?.metadata()?;
        if restore.journal.created_identity != Some((metadata.dev(), metadata.ino())) {
            return Err(store::error(
                "created worktree changed after the first restore step",
            ));
        }
    }
    if restore.journal.editor == Some(State::Started) {
        restore.journal.editor = Some(State::NeedsReview);
        store::replace(db, KIND, id, &restore)?;
    } else if restore.journal.editor == Some(State::Planned) {
        restore.journal.editor = Some(State::Started);
        store::replace(db, KIND, id, &restore)?;
        let layout = snapshot
            .editor
            .as_ref()
            .ok_or_else(|| store::error("editor layout is unavailable"))?;
        restore.journal.editor = Some(if layout.open(&root, &checkout).is_ok() {
            State::Success
        } else {
            State::NeedsReview
        });
        store::replace(db, KIND, id, &restore)?;
    }
    if restore.journal.terminal == Some(State::Started) {
        restore.journal.terminal = Some(State::NeedsReview);
        store::replace(db, KIND, id, &restore)?;
    } else if restore.journal.terminal == Some(State::Planned) {
        restore.journal.terminal = Some(State::Started);
        store::replace(db, KIND, id, &restore)?;
        let layout = snapshot
            .terminal
            .as_ref()
            .ok_or_else(|| store::error("tmux layout is unavailable"))?;
        restore.journal.terminal =
            Some(if layout.rebuild(locations, &root, &checkout, id).is_ok() {
                State::Success
            } else {
                State::NeedsReview
            });
        store::replace(db, KIND, id, &restore)?;
    }
    if restore.journal.services == Some(State::Started) {
        restore.journal.services = Some(State::NeedsReview);
        store::replace(db, KIND, id, &restore)?;
    } else if restore.journal.services == Some(State::Planned) {
        let compose = restore
            .plan
            .compose
            .as_ref()
            .ok_or_else(|| store::error("Compose plan is unavailable"))?;
        restore.journal.services = Some(State::Started);
        store::replace(db, KIND, id, &restore)?;
        restore.journal.services = Some(if compose.start(&root, &checkout).is_ok() {
            State::Success
        } else {
            State::NeedsReview
        });
        store::replace(db, KIND, id, &restore)?;
    }
    store::print(&restore)
}

fn pending_adapters(journal: &Journal) -> bool {
    [journal.editor, journal.terminal, journal.services]
        .into_iter()
        .flatten()
        .any(|state| matches!(state, State::Planned | State::Started))
}

fn rollback(locations: &Locations, db: &Db, id: &str, approval: &str) -> io::Result<()> {
    let _lease = store::lock(&locations.state.join("restore.lock"))?;
    let mut restore: Restore = store::get(db, KIND, id)?;
    if digest(&restore.plan)? != approval || restore.hash != approval {
        return Err(store::error(
            "rollback requires the original reviewed plan hash",
        ));
    }
    if restore.journal.state == State::RolledBack {
        return store::print(&restore);
    }
    if restore
        .journal
        .services
        .is_some_and(|state| matches!(state, State::Started | State::Success | State::NeedsReview))
    {
        return Err(store::error(
            "review the separately started services before rolling back the workspace",
        ));
    }
    if restore.journal.state != State::Success {
        return Err(store::error("restore lacks a recorded successful apply"));
    }
    let checkout = restore
        .plan
        .checkout
        .as_ref()
        .ok_or_else(|| store::error("restore plan is incomplete"))?;
    let identity = restore
        .journal
        .created_identity
        .ok_or_else(|| store::error("restore created no worktree"))?;
    let root = store::root(locations, &restore.plan.root)?;
    let dir = root.open()?;
    let meta = store::file(&dir, &checkout.destination, true)?.metadata()?;
    if identity != (meta.dev(), meta.ino()) {
        return Err(store::error("worktree identity changed"));
    }
    let repository = Repository::find(&root, &checkout.source.worktree)?;
    repository.config_safe()?;
    let target = root.path.join(&checkout.destination);
    let output = tools::bounded(
        repository
            .command()
            .args(["worktree", "list", "--porcelain", "-z"]),
        3,
        32 * 1024,
    )?;
    use std::os::unix::ffi::OsStrExt;
    let mut expected = b"worktree ".to_vec();
    expected.extend_from_slice(target.as_os_str().as_bytes());
    let head = format!("HEAD {}", checkout.desired_oid);
    let found = output
        .bytes
        .split(|byte| *byte == 0)
        .collect::<Vec<_>>()
        .split(|field| field.is_empty())
        .any(|entry| {
            entry.first() == Some(&expected.as_slice())
                && entry.contains(&head.as_bytes())
                && entry.contains(&b"detached".as_slice())
        });
    if !output.status.success() || !found {
        return Err(store::error(
            "worktree moved to a different revision or branch",
        ));
    }
    // Git's ordinary remove refuses dirty, locked, and untracked worktrees.
    let output = tools::bounded(
        repository
            .command()
            .args(["worktree", "remove", "--"])
            .arg(target),
        15,
        4096,
    )?;
    if !output.status.success() {
        return Err(store::error(
            "Git refused to remove the worktree; its files were preserved",
        ));
    }
    transition(db, &mut restore, State::RolledBack)?;
    store::print(&restore)
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let values = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid restore argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let db = store::open(locations)?;
    match values.as_slice() {
        ["plan", id, options @ ..] => {
            let (fresh, options) = match options {
                ["--fresh", path, remaining @ ..] => (Some(*path), remaining),
                _ => (None, options),
            };
            if options.len() > 3 || !options.iter().all(|option| matches!(*option, "--editor" | "--tmux" | "--compose")) {
                return Err(store::error("invalid restore plan options"));
            }
            preview(locations, &db, id, fresh, options.contains(&"--editor"), options.contains(&"--tmux"), options.contains(&"--compose"))
        }
        ["apply", id, "--approve", hash] => apply(locations, &db, id, hash, false),
        ["apply", id, "--approve", hash, "--approve-services"] => apply(locations, &db, id, hash, true),
        ["services-ready", id] => {
            let restore: Restore = store::get(&db, KIND, id)?;
            if restore.journal.services != Some(State::Success) {
                return Err(store::error("the reviewed service start has not succeeded"));
            }
            let root = store::root(locations, &restore.plan.root)?;
            let compose = restore.plan.compose.as_ref().ok_or_else(|| store::error("plan has no services"))?;
            let checkout = restore.plan.checkout.as_ref().ok_or_else(|| store::error("plan has no checkout"))?;
            store::print(&serde_json::json!({"ready":compose.ready(&root,checkout)?}))
        }
        ["rollback", id, "--approve", hash] => rollback(locations, &db, id, hash),
        ["inspect", id] => {
            let restore: Restore = store::get(&db, KIND, id)?;
            store::root(locations, &restore.plan.root)?.open()?;
            store::print(&restore)
        }
        _ => Err(store::error("usage: devatlas restore plan SNAPSHOT [--fresh DIR] | inspect PLAN | apply|rollback PLAN --approve HASH")),
    }
}

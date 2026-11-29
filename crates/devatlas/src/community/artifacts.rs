use super::{
    runs::{self, Run, Version},
    store,
};
use crate::{
    catalog,
    ipc::Locations,
    linux,
    sqlite::{Db, Value::*},
};
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, io};

const NOTEBOOK_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cell {
    pub path: String,
    pub revision: String,
    pub id: String,
    pub execution: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Artifact {
    pub id: String,
    pub run: String,
    pub direction: String,
    pub path: String,
    pub version: Version,
    pub cell: Option<Cell>,
    pub observed_utc_ms: i64,
}

pub(super) fn issue(db: &Db, run: &str, notebook: bool) -> io::Result<String> {
    let token = catalog::random_id()?;
    db.run(
        "INSERT INTO run_tokens VALUES(?,?,?)",
        &[
            Text(run),
            Text(blake3::hash(token.as_bytes()).to_hex().as_str()),
            Int(i64::from(notebook)),
        ],
    )?;
    Ok(format!("{run}.{token}"))
}

pub(super) fn close(db: &Db, run: &str) -> io::Result<()> {
    Ok(db.run("DELETE FROM run_tokens WHERE run=?", &[Text(run)])?)
}

pub(super) fn visible(dir: &std::fs::File, event: &Artifact) -> bool {
    store::allowed(dir, &event.path, false).is_ok()
        && event
            .cell
            .as_ref()
            .is_none_or(|cell| store::allowed(dir, &cell.path, false).is_ok())
}

pub(super) fn register(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let values: Vec<_> = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("expected UTF-8 artifact arguments"))
        })
        .collect::<io::Result<_>>()?;
    if let ["list", root] = values.as_slice() {
        let dir = store::root(locations, root)?.open()?;
        let db = store::open(locations)?;
        let mut events = store::list::<Artifact>(&db, "artifact", root, 80)?;
        events.retain(|event| visible(&dir, event));
        return store::print(&events);
    }
    let (direction, path, cell_args) = match values.as_slice() {
        ["register", direction @ ("input" | "output"), path, rest @ ..] => (*direction, *path, rest),
        _ => return Err(store::error("usage: devatlas artifact register input|output PATH [NOTEBOOK DIGEST CELL EXECUTION_ID]")),
    };
    let token = std::env::var("DEVATLAS_RUN_TOKEN")
        .map_err(|_| store::error("registration requires an opted-in live run"))?;
    let (run_id, secret) = token
        .split_once('.')
        .filter(|(id, token)| store::id(id) && store::id(token))
        .ok_or_else(|| store::error("invalid run registration token"))?;
    let lease_path = locations.state.join(format!("run-{run_id}.lock"));
    let live =
        || matches!(store::lock(&lease_path), Err(err) if err.kind() == io::ErrorKind::WouldBlock);
    if !live() {
        return Err(store::error(
            "registration requires an active run supervisor",
        ));
    }
    let digest = blake3::hash(secret.as_bytes()).to_hex();
    let db = store::open(locations)?;
    let mut token = db.prepare("SELECT notebook FROM run_tokens WHERE run=? AND digest=?")?;
    token.bind(&[Text(run_id), Text(digest.as_str())])?;
    if !token.next()? {
        return Err(store::error("run registration token is expired or invalid"));
    }
    let notebook = token.int(0) != 0;
    drop(token);
    let run: Run = store::get(&db, "run", run_id)?;
    let declarations = if direction == "input" {
        &run.inputs
    } else {
        &run.outputs
    };
    if run.state != "started" || !declarations.iter().any(|item| item.path == path) {
        return Err(store::error(
            "registration path was not declared for this live run",
        ));
    }
    let dir = store::root(locations, &run.root)?.open()?;
    let cell = match cell_args {
        [] => None,
        [path, revision, id, execution]
            if notebook
                && store::id(execution)
                && id.len() <= 64
                && !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                && path.ends_with(".ipynb") =>
        {
            let file = store::file(&dir, path, false)?;
            let bytes = linux::read_bounded(&file, NOTEBOOK_LIMIT)?;
            if bytes.len() > NOTEBOOK_LIMIT
                || blake3::hash(&bytes).to_hex().as_str() != *revision
                || runs::version(&dir, path)?.digest != *revision
            {
                return Err(store::error("notebook revision changed or is invalid"));
            }
            let doc: serde_json::Value = serde_json::from_slice(&bytes)?;
            let matching = doc["cells"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|cell| cell["id"].as_str() == Some(id) && cell["cell_type"] == "code")
                .count();
            if matching != 1 {
                return Err(store::error(
                    "notebook code cell could not be uniquely resolved",
                ));
            }
            Some(Cell {
                path: (*path).into(),
                revision: (*revision).into(),
                id: (*id).into(),
                execution: (*execution).into(),
            })
        }
        _ => return Err(store::error("invalid or unapproved notebook registration")),
    };
    let event = Artifact {
        id: catalog::random_id()?,
        run: run.id,
        direction: direction.into(),
        path: path.into(),
        version: runs::version(&dir, path)?,
        cell,
        observed_utc_ms: store::timestamp(),
    };
    let bytes = serde_json::to_vec(&event)?;
    db.transaction(|| {
        if !live()
            || db.scalar(
                "SELECT count(*) FROM run_tokens WHERE run=? AND digest=?",
                &[Text(run_id), Text(digest.as_str())],
            )? != 1
        {
            return Err(crate::sqlite::Error(23));
        }
        store::insert_row(&db, "artifact", &run.root, &event.id, &bytes)
    })?;
    store::print(&event.id)
}

use super::{
    artifacts::{self, Artifact, Cell},
    runs::{self, Run, Version},
    store,
};
use crate::{ipc::Locations, policy, sqlite::Value::*};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, ffi::OsString, io};

const RUN_LIMIT: i64 = 24;
const EDGE_LIMIT: usize = 80;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Relation {
    Used,
    Produced,
    DeclaredInput,
    DeclaredOutput,
    RelatedTo,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Evidence {
    Observed,
    Declared,
    Inferred,
    Attributed,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Edge {
    relation: Relation,
    evidence: Evidence,
    origin: String,
    reason: String,
    run: String,
    path: String,
    artifact_kind: String,
    digest: Option<String>,
    utc_ms: i64,
    cell: Option<Cell>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct History {
    schema: u32,
    root: String,
    path: String,
    current_digest: Option<String>,
    producer_state: String,
    competing_candidates: Vec<String>,
    edges: Vec<Edge>,
    partial: bool,
}

fn artifact_kind(path: &str) -> String {
    match path.rsplit('.').next().unwrap_or_default() {
        "safetensors" | "ckpt" | "pt" | "onnx" => "model_checkpoint",
        "csv" | "parquet" | "jsonl" => "dataset",
        "lock" | "toml" | "yaml" | "yml" => "configuration",
        "log" => "log",
        _ => policy::kind(std::path::Path::new(path)),
    }
    .into()
}

fn participates(version: &Option<Version>, current: &Option<Version>) -> bool {
    version
        .as_ref()
        .zip(current.as_ref())
        .is_some_and(|(a, b)| a == b)
}

pub(super) fn read(locations: &Locations, root: &str, path: &str) -> io::Result<History> {
    let dir = store::root(locations, root)?.open()?;
    store::allowed(&dir, path, false)?;
    let current = runs::version(&dir, path).ok();
    let db = store::open(locations)?;
    let mut graph = History {
        schema: 1,
        root: root.into(),
        path: path.into(),
        current_digest: current.as_ref().map(|version| version.digest.clone()),
        producer_state: "unknown".into(),
        competing_candidates: Vec::new(),
        edges: Vec::new(),
        partial: false,
    };
    let mut row = db.prepare(
        "SELECT r.body FROM records r WHERE r.kind='run' AND r.root=? AND EXISTS(
            SELECT 1 FROM json_each(CAST(r.body AS TEXT),'$.inputs') WHERE json_extract(value,'$.path')=?
            UNION ALL
            SELECT 1 FROM json_each(CAST(r.body AS TEXT),'$.outputs') WHERE json_extract(value,'$.path')=?
        ) ORDER BY r.created DESC,r.id DESC LIMIT ?",
    )?;
    row.bind(&[Text(root), Text(path), Text(path), Int(RUN_LIMIT + 1)])?;
    let mut candidates = BTreeSet::new();
    let mut producers = BTreeSet::new();
    let mut run_ids = BTreeSet::new();
    while row.next()? {
        if run_ids.len() == RUN_LIMIT as usize {
            graph.partial = true;
            break;
        }
        let run: Run = serde_json::from_slice(row.blob(0))?;
        run_ids.insert(run.id.clone());
        if store::allowed(&dir, &run.cwd, true).is_err() {
            continue;
        }
        for (input, items) in [(false, &run.outputs), (true, &run.inputs)] {
            for item in items {
                if store::allowed(&dir, &item.path, false).is_err() {
                    continue;
                }
                let inferred = !input
                    && run.state == "completed"
                    && item.before != item.after
                    && item.after.is_some();
                if inferred && item.path == path && participates(&item.after, &current) {
                    candidates.insert(run.id.clone());
                }
                let mut edge = Edge {
                    relation: if input {
                        Relation::DeclaredInput
                    } else {
                        Relation::DeclaredOutput
                    },
                    evidence: Evidence::Declared,
                    origin: "run_arguments".into(),
                    reason: "registered path at run start".into(),
                    run: run.id.clone(),
                    path: item.path.clone(),
                    artifact_kind: artifact_kind(&item.path),
                    digest: item.before.as_ref().map(|value| value.digest.clone()),
                    utc_ms: run.started_utc_ms,
                    cell: None,
                };
                graph.edges.push(edge.clone());
                if inferred {
                    edge.relation = Relation::RelatedTo;
                    edge.evidence = Evidence::Inferred;
                    edge.origin = "post_run_observation".into();
                    edge.reason = "candidate based on declared output path and changed version during the run interval".into();
                    edge.digest = item.after.as_ref().map(|value| value.digest.clone());
                    edge.utc_ms = run.ended_utc_ms.unwrap_or(run.started_utc_ms);
                    graph.edges.push(edge);
                } else if input && run.state == "completed" && item.before != item.after {
                    edge.relation = Relation::RelatedTo;
                    edge.evidence = Evidence::Observed;
                    edge.origin = "post_run_observation".into();
                    edge.reason = "input version changed during the run interval".into();
                    edge.digest = item.after.as_ref().map(|value| value.digest.clone());
                    edge.utc_ms = run.ended_utc_ms.unwrap_or(run.started_utc_ms);
                    graph.edges.push(edge);
                }
            }
        }
    }
    let mut row = db.prepare(
        "SELECT a.body FROM records a WHERE a.kind='artifact' AND a.root=? AND
         (json_extract(CAST(a.body AS TEXT),'$.path')=? OR
          EXISTS (SELECT 1 FROM json_each(?) WHERE value=json_extract(CAST(a.body AS TEXT),'$.run')))
         ORDER BY a.created DESC,a.id DESC LIMIT ?",
    )?;
    let related = serde_json::to_string(&run_ids)?;
    row.bind(&[
        Text(root),
        Text(path),
        Text(&related),
        Int(EDGE_LIMIT as i64 + 1),
    ])?;
    let mut verified = Vec::new();
    while row.next()? {
        if verified.len() >= EDGE_LIMIT {
            graph.partial = true;
            break;
        }
        let event: Artifact = serde_json::from_slice(row.blob(0))?;
        if !artifacts::visible(&dir, &event) {
            continue;
        }
        let output = event.direction == "output";
        if output && event.path == path && current.as_ref() == Some(&event.version) {
            producers.insert(event.run.clone());
        }
        verified.push(Edge {
            relation: if output {
                Relation::Produced
            } else {
                Relation::Used
            },
            evidence: Evidence::Observed,
            origin: "cooperative_registration".into(),
            reason:
                "cooperating command reported the operation and DevAtlas verified the file version"
                    .into(),
            run: event.run,
            artifact_kind: artifact_kind(&event.path),
            path: event.path,
            digest: Some(event.version.digest),
            utc_ms: event.observed_utc_ms,
            cell: event.cell,
        });
    }
    verified.append(&mut graph.edges);
    graph.partial |= verified.len() > EDGE_LIMIT;
    verified.truncate(EDGE_LIMIT);
    graph.edges = verified;
    graph.producer_state = match (producers.len(), candidates.len(), graph.partial) {
        (1, _, false) => "observed",
        (2.., _, _) | (0, 2.., _) => "competing",
        (0, 1, false) => "candidate",
        _ => "unknown",
    }
    .into();
    graph.competing_candidates = producers
        .union(&candidates)
        .cloned()
        .take(EDGE_LIMIT)
        .collect();
    Ok(graph)
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let values: Vec<_> = args.iter().filter_map(|arg| arg.to_str()).collect();
    match values.as_slice() {
        [root, path] if values.len() == args.len() => store::print(&read(locations, root, path)?),
        _ => Err(store::error("usage: devatlas lineage ROOT_ID PATH")),
    }
}

use super::{runs, store};
use crate::{ipc::Locations, sqlite::Value::*};
use serde::Serialize;
use std::{ffi::OsString, io};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS timeline_files(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    root TEXT NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    file INTEGER NOT NULL, path BLOB NOT NULL, rev INTEGER NOT NULL,
    observed_ms INTEGER NOT NULL, modified_ns INTEGER NOT NULL, action TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS timeline_scope ON timeline_files(root,observed_ms,seq);
CREATE TRIGGER IF NOT EXISTS timeline_add AFTER INSERT ON files BEGIN
    INSERT INTO timeline_files(root,file,path,rev,observed_ms,modified_ns,action)
    VALUES(new.root,new.id,new.path,new.rev,CAST(unixepoch('subsec')*1000 AS INTEGER),new.mtime,'indexed');
END;
CREATE TRIGGER IF NOT EXISTS timeline_update AFTER UPDATE OF rev ON files WHEN old.rev != new.rev BEGIN
    INSERT INTO timeline_files(root,file,path,rev,observed_ms,modified_ns,action)
    VALUES(new.root,new.id,new.path,new.rev,CAST(unixepoch('subsec')*1000 AS INTEGER),new.mtime,'changed');
END;
CREATE TRIGGER IF NOT EXISTS timeline_delete AFTER DELETE ON files BEGIN
    INSERT INTO timeline_files(root,file,path,rev,observed_ms,modified_ns,action)
    SELECT old.root,old.id,old.path,old.rev,CAST(unixepoch('subsec')*1000 AS INTEGER),old.mtime,'removed'
    WHERE EXISTS(SELECT 1 FROM roots WHERE id=old.root);
END;
CREATE TRIGGER IF NOT EXISTS timeline_prune AFTER INSERT ON timeline_files WHEN new.seq%128=0 BEGIN
    DELETE FROM timeline_files WHERE seq<=new.seq-10000;
END;
";

#[derive(Serialize)]
struct Event {
    id: String,
    kind: String,
    utc_ms: i64,
    source: serde_json::Value,
}

const PAGE: usize = 60;

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    let args: Vec<_> = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid timeline arguments"))
        })
        .collect::<io::Result<_>>()?;
    let (root, before, tie) = match args.as_slice() {
        [root] => (*root, i64::MAX, ""),
        [root, "--before", cursor] => {
            let (time, id) = cursor
                .split_once(':')
                .filter(|(_, id)| {
                    id.len() <= 128
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':'))
                })
                .ok_or_else(|| store::error("invalid timeline cursor"))?;
            (
                *root,
                time.parse()
                    .map_err(|_| store::error("invalid timeline timestamp"))?,
                id,
            )
        }
        _ => {
            return Err(store::error(
                "usage: devatlas timeline ROOT_ID [--before CURSOR]",
            ))
        }
    };
    let enrolled = store::root(locations, root)?;
    let dir = enrolled.open()?;
    let db = store::catalog_db(locations)?;
    let community = store::open(locations)?;
    runs::recover(locations, &community)?;
    let params = [Text(root), Int(before), Text(tie), Int((PAGE * 4) as i64)];
    let mut events = Vec::new();
    let mut row = db.prepare(
        "SELECT 'file-'||printf('%020d',seq) AS event_id,path,file,rev,observed_ms,modified_ns,action
         FROM timeline_files WHERE root=?1 AND (observed_ms,event_id)<(?2,?3)
         ORDER BY observed_ms DESC,seq DESC LIMIT ?4",
    )?;
    row.bind(&params)?;
    while row.next()? {
        let path = row.blob(1);
        let path = std::str::from_utf8(path).ok();
        if let Some(path) = path.filter(|path| store::allowed(&dir, path, false).is_ok()) {
            events.push(Event {
                id: row.text(0),
                kind: "file".into(),
                utc_ms: row.int(4),
                source: serde_json::json!({"path":path,"file_id":row.int(2),"revision":row.int(3),
                                            "mtime_ns":row.int(5),"action":row.text(6)}),
            });
        }
    }
    let mut row = db.prepare(
        "SELECT 'git-'||printf('%020d',r.id)||'-'||h.oid AS event_id,r.path,h.oid,h.time*1000 AS utc_ms,h.author_time
         FROM history h JOIN repositories r ON r.id=h.repo WHERE r.root=?1
         AND (utc_ms,event_id)<(?2,?3) ORDER BY utc_ms DESC,event_id DESC LIMIT ?4",
    )?;
    row.bind(&params)?;
    while row.next()? {
        let path = row.blob(1);
        let relative = crate::linux::path(path);
        if crate::git::approved_metadata(&enrolled, relative).is_some() {
            let path = if path.is_empty() {
                Some(".")
            } else {
                relative.to_str()
            };
            if let Some(path) = path {
                events.push(Event {
                    id: row.text(0),
                    kind: "commit".into(),
                    utc_ms: row.int(3),
                    source: serde_json::json!({"worktree":path,"oid":row.text(2),
                                      "author_utc_ms":(row.int(4)!=0).then_some(row.int(4)*1000)}),
                });
            }
        }
    }
    let mut row = community.prepare(
        "SELECT kind||'-'||id AS event_id,kind,id,created,body FROM records
         WHERE root=?1 AND kind IN ('run','snapshot','restore','capture')
         AND (created,event_id)<(?2,?3) ORDER BY created DESC,event_id DESC LIMIT ?4",
    )?;
    row.bind(&params)?;
    while row.next()? {
        let kind = row.text(1);
        let source = if kind == "run" {
            let run: runs::Run = serde_json::from_slice(row.blob(4))?;
            if store::allowed(&dir, &run.cwd, true).is_err() {
                continue;
            }
            serde_json::json!({"id":run.id,"cwd":run.cwd,"state":run.state,
                               "started_utc_ms":run.started_utc_ms,"ended_utc_ms":run.ended_utc_ms})
        } else {
            serde_json::json!({"id":row.text(2)})
        };
        events.push(Event {
            id: row.text(0),
            kind,
            utc_ms: row.int(3),
            source,
        });
    }
    events.sort_unstable_by(|a, b| (b.utc_ms, &b.id).cmp(&(a.utc_ms, &a.id)));
    let partial = events.len() > PAGE;
    events.truncate(PAGE);
    let next = events
        .last()
        .filter(|_| partial)
        .map(|event| format!("{}:{}", event.utc_ms, event.id));
    store::print(
        &serde_json::json!({"schema":1,"root":root,"time_basis":"UTC","events":events,"next":next}),
    )
}

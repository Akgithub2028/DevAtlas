use crate::{
    catalog::{self, Root},
    extract::{self, Anchor, Extraction, Input},
    linux::{self, Stamp},
    policy,
    sqlite::{
        Db, Result,
        Value::{Blob, Int, Text},
    },
    worker::Error,
};
use std::{
    fs::File,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS enrichments(
    id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    rev INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'queued',
    generation INTEGER NOT NULL DEFAULT 0, fingerprint INTEGER NOT NULL DEFAULT 0,
    body TEXT NOT NULL DEFAULT '', anchors TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX IF NOT EXISTS enrichment_queue ON enrichments(state,id);
CREATE INDEX IF NOT EXISTS enrichment_bodies ON enrichments(id) WHERE body<>'';
CREATE TRIGGER IF NOT EXISTS enrich_new AFTER INSERT ON files
WHEN new.kind IN ('pdf','image','audio','video','notebook') OR (new.kind='config' AND new.ext IN ('json','toml','yaml','yml','ini')) OR (new.kind='code' AND new.ext IN ('py','rs','js','jsx','mjs','cjs','ts','tsx','go','c','h','cpp','cc','cxx','hpp','hh','hxx')) BEGIN
    INSERT INTO enrichments(id,rev) VALUES(new.id,new.rev);
END;
CREATE TRIGGER IF NOT EXISTS enrich_changed AFTER UPDATE OF rev ON files
WHEN new.rev<>old.rev BEGIN
    DELETE FROM enrichments WHERE id=new.id;
    INSERT INTO enrichments(id,rev) SELECT new.id,new.rev WHERE new.kind IN ('pdf','image','audio','video','notebook') OR (new.kind='config' AND new.ext IN ('json','toml','yaml','yml','ini')) OR (new.kind='code' AND new.ext IN ('py','rs','js','jsx','mjs','cjs','ts','tsx','go','c','h','cpp','cc','cxx','hpp','hh','hxx'));
END;
INSERT OR IGNORE INTO enrichments(id,rev)
    SELECT id,rev FROM files WHERE kind IN ('pdf','image','audio','video','notebook') OR (kind='config' AND ext IN ('json','toml','yaml','yml','ini')) OR (kind='code' AND ext IN ('py','rs','js','jsx','mjs','cjs','ts','tsx','go','c','h','cpp','cc','cxx','hpp','hh','hxx'));
";

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct Span {
    pub start: usize,
    pub end: usize,
    pub anchor: Anchor,
}

struct Job {
    id: i64,
    rev: i64,
    relative: PathBuf,
    stamp: Stamp,
    root: Root,
    kind: String,
    lsp: Vec<u8>,
    window: Option<(u64, u64)>,
}

impl Job {
    fn open(&self) -> Option<File> {
        let directory = self.root.open().ok()?;
        if !policy::path_allowed(&directory, &self.relative).ok()? {
            return None;
        }
        let file = linux::open_beneath(&directory, &self.relative, false).ok()?;
        let file = linux::readable(&file).ok()?;
        (Stamp::from(file.metadata().ok()?) == self.stamp).then_some(file)
    }

    fn extract(
        &self,
        cancelled: &AtomicBool,
        data: &std::path::Path,
    ) -> std::result::Result<Extraction, Error> {
        if self.stamp.size < 0 || self.stamp.size > 256 * 1024 * 1024 {
            return Err(Error::OutputLimit);
        }
        if !extract::supported(&self.kind, &self.relative) {
            return Err(Error::Unavailable);
        }
        let file = self.open().ok_or(Error::Cancelled)?;
        let input = Input {
            file: &file,
            deadline: Instant::now() + Duration::from_secs(22),
            cancelled: &|| cancelled.load(Ordering::Relaxed),
        };
        let mut result = if self.window.is_some() {
            crate::media::extract(&input, &self.kind, data, self.window)
        } else {
            extract::run(
                &self.kind,
                &input,
                self.root.notebook_outputs,
                &self.relative,
                data,
            )
        };
        if let Ok(result) = &mut result {
            crate::lsp::append(&file, &self.lsp, result);
        }
        if self.open().is_none() {
            return Err(Error::Cancelled);
        }
        result
    }
}

type Completed = (Job, std::result::Result<Extraction, Error>);
type InFlight = (mpsc::Receiver<Completed>, Arc<AtomicBool>, String);

pub(crate) struct Enricher {
    active: Option<InFlight>,
    data: PathBuf,
    checked: Option<Instant>,
    fingerprints: Vec<(&'static str, i64)>,
}

impl Enricher {
    pub fn new(data: PathBuf) -> Self {
        Self {
            active: None,
            data,
            checked: None,
            fingerprints: Vec::new(),
        }
    }

    pub fn busy(&self) -> bool {
        self.active.is_some()
    }

    pub fn cancel(&self) {
        if let Some((_, token, _)) = &self.active {
            token.store(true, Ordering::Relaxed);
        }
    }

    pub fn step(&mut self, db: &Db, roots: &[Root], paused: bool) -> Result<bool> {
        if let Some((receiver, cancelled, root)) = &self.active {
            if !roots.iter().any(|r| r.id == *root && current(r)) {
                cancelled.store(true, Ordering::Relaxed);
            }
            match receiver.try_recv() {
                Ok((job, result)) => {
                    let keep = !cancelled.load(Ordering::Relaxed);
                    self.active = None;
                    if keep && roots.iter().any(|r| r.id == job.root.id && current(r)) {
                        let fingerprint = self
                            .fingerprints
                            .iter()
                            .find(|(kind, _)| *kind == job.kind)
                            .map_or(0, |(_, value)| *value);
                        save(db, &job, result, fingerprint)?;
                    }
                    return Ok(true);
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(false),
                Err(mpsc::TryRecvError::Disconnected) => self.active = None,
            }
        }
        if paused {
            return Ok(false);
        }
        if self
            .checked
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(30))
        {
            self.refresh(db)?;
            self.checked = Some(Instant::now());
        }
        let mut row = db.prepare(
            "SELECT f.id,f.rev,f.path,f.dev,f.ino,f.size,f.mtime,f.ctime,f.root,f.kind,l.body,coalesce(m.start,0),coalesce(m.end,0)
            FROM enrichments e JOIN files f ON f.id=e.id AND f.rev=e.rev
            JOIN roots r ON r.id=f.root JOIN jobs j ON j.root=r.id
            LEFT JOIN lsp_metadata l ON l.file=f.id AND l.rev=f.rev
            LEFT JOIN media_requests m ON m.file=f.id AND m.rev=f.rev
            WHERE e.state='queued' AND r.coverage IN ('current','polling','partial')
            AND j.state='succeeded' ORDER BY e.id LIMIT 1",
        )?;
        if !row.next()? {
            return Ok(false);
        }
        let Some(root) = roots.iter().find(|r| r.id == row.text(8) && current(r)) else {
            return Ok(false);
        };
        let job = Job {
            id: row.int(0),
            rev: row.int(1),
            relative: linux::path(row.blob(2)).to_owned(),
            stamp: catalog::stamp(&row, 3),
            root: root.clone(),
            kind: row.text(9),
            lsp: row.blob(10).to_vec(),
            window: (row.int(12) > 0).then(|| (row.int(11) as u64, row.int(12) as u64)),
        };
        let (send, receive) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = cancelled.clone();
        let root = root.id.clone();
        let data = self.data.clone();
        thread::Builder::new()
            .name("atlas-extractor".into())
            .spawn(move || {
                let result = job.extract(&token, &data);
                let _ = send.send((job, result));
            })
            .map_err(|_| crate::sqlite::Error(10))?;
        self.active = Some((receive, cancelled, root));
        Ok(true)
    }

    fn refresh(&mut self, db: &Db) -> Result<()> {
        self.fingerprints = [
            ("notebook", &[][..]),
            ("code", &[][..]),
            ("config", &[][..]),
            (
                "pdf",
                &[
                    "/usr/bin/pdfinfo",
                    "/usr/bin/pdftotext",
                    "/usr/bin/pdftoppm",
                    "/usr/bin/tesseract",
                ][..],
            ),
            ("image", &["/usr/bin/ffmpeg", "/usr/bin/tesseract"][..]),
            ("audio", &["/usr/bin/ffprobe", "/usr/bin/ffmpeg"][..]),
            (
                "video",
                &["/usr/bin/ffprobe", "/usr/bin/ffmpeg", "/usr/bin/tesseract"][..],
            ),
        ]
        .into_iter()
        .map(|(kind, tools)| {
            let mut fingerprint = format!("extract-1:{}", crate::worker::sandbox_abi());
            if matches!(kind, "audio" | "video") {
                use std::fmt::Write;
                let stamp = crate::packs::fingerprint(&self.data, "whisper");
                let runtime = crate::speech::executable()
                    .and_then(|p| std::fs::metadata(p).ok())
                    .map(Stamp::from);
                let _ = write!(fingerprint, ":{stamp:?}:{runtime:?}");
            }
            use std::fmt::Write;
            if matches!(kind, "pdf" | "image" | "video") {
                let ocr = crate::packs::fingerprint(&self.data, "ocr");
                let runtime = extract::ocr_runtime()
                    .and_then(|p| std::fs::metadata(p.join("bin/tesseract")).ok())
                    .map(Stamp::from);
                let _ = write!(fingerprint, ":{ocr:?}:{runtime:?}");
            }
            for tool in tools {
                let stamp = std::fs::metadata(tool).ok().map(Stamp::from);
                let _ = write!(fingerprint, ":{tool}:{stamp:?}");
            }
            let hash = linux::digest(fingerprint.as_bytes());
            (kind, i64::from_le_bytes(hash[..8].try_into().unwrap()))
        })
        .collect();
        for &(kind, value) in &self.fingerprints {
            let setting = format!("extractor_{kind}");
            let previous = db.scalar(
                "SELECT coalesce((SELECT value FROM settings WHERE key=?1),0)",
                &[Text(&setting)],
            )?;
            if previous == value {
                continue;
            }
            db.transaction(|| {
                db.run("UPDATE enrichments SET state='queued',body='',anchors='[]',
                    generation=generation+1 WHERE fingerprint<>?1 AND state!='queued'
                    AND id IN (SELECT id FROM files WHERE kind=?2)", &[Int(value), Text(kind)])?;
                db.run("INSERT INTO changes(file_id) SELECT e.id FROM enrichments e JOIN files f ON f.id=e.id
                    WHERE e.state='queued' AND e.generation>0 AND f.kind=?1", &[Text(kind)])?;
                db.run("INSERT INTO settings VALUES(?1,?2)
                    ON CONFLICT(key) DO UPDATE SET value=excluded.value", &[Text(&setting), Int(value)])
            })?;
        }
        Ok(())
    }
}

fn current(root: &Root) -> bool {
    root.job == "succeeded" && matches!(root.coverage.as_str(), "current" | "polling" | "partial")
}

fn save(
    db: &Db,
    job: &Job,
    result: std::result::Result<Extraction, Error>,
    fingerprint: i64,
) -> Result<()> {
    if job.window.is_none()
        && matches!(job.kind.as_str(), "audio" | "video")
        && db.scalar(
            "SELECT EXISTS(SELECT 1 FROM media_requests WHERE file=?1 AND rev=?2)",
            &[Int(job.id), Int(job.rev)],
        )? != 0
    {
        return Ok(());
    }
    if job.kind == "code" {
        let mut current = db.prepare("SELECT body FROM lsp_metadata WHERE file=?1 AND rev=?2")?;
        current.bind(&[Int(job.id), Int(job.rev)])?;
        let current_body = if current.next()? {
            current.blob(0)
        } else {
            &[]
        };
        if current_body != job.lsp {
            return Ok(());
        }
    }
    let (mut state, mut result) = match result {
        Ok(extracted) => (
            if extracted.partial {
                "partial"
            } else {
                "indexed"
            },
            extracted,
        ),
        Err(error) => (
            match error {
                Error::Unavailable => "decoder_unavailable",
                Error::IsolationUnavailable => "isolation_unavailable",
                Error::Cancelled => "source_unavailable",
                Error::Deadline => "deadline_exceeded",
                Error::OutputLimit => "extraction_limit",
                Error::Decode => "decode_failed",
            },
            Extraction::default(),
        ),
    };
    if job.open().is_none() {
        result = Extraction::default();
        state = "source_unavailable";
    }
    let mut previous_size = 0;
    if let Some((start, end)) = job.window {
        let mut prior = db.prepare(
            "SELECT e.body,e.anchors FROM enrichments e JOIN media_requests m ON m.file=e.id
            WHERE e.id=?1 AND e.rev=?2 AND m.rev=?2 AND m.start=?3 AND m.end=?4",
        )?;
        prior.bind(&[
            Int(job.id),
            Int(job.rev),
            Int(start as i64),
            Int(end as i64),
        ])?;
        if !prior.next()? {
            return Ok(());
        }
        let body = prior.text(0);
        previous_size = body.len() as i64;
        let spans = serde_json::from_str::<Vec<Span>>(&prior.text(1)).unwrap_or_default();
        for span in spans {
            let Some(text) = body.get(span.start..span.end) else {
                continue;
            };
            if !result.chunks.iter().any(|(known, anchor)| {
                known == text
                    && anchor.start_ms == span.anchor.start_ms
                    && anchor.end_ms == span.anchor.end_ms
            }) {
                result.push(text, span.anchor);
            }
        }
    }
    let size: i64 = result
        .chunks
        .iter()
        .map(|(text, _)| text.len() as i64 + 1)
        .sum();
    if size > 0 {
        let total = db.scalar(
            "SELECT coalesce(sum(length(CAST(body AS BLOB))),0)
            FROM enrichments WHERE body<>''",
            &[],
        )?;
        let scoped = db.scalar(
            "SELECT coalesce(sum(length(CAST(e.body AS BLOB))),0)
            FROM enrichments e INDEXED BY enrichment_bodies JOIN files f ON f.id=e.id
            WHERE e.body<>'' AND f.root=?1",
            &[Text(&job.root.id)],
        )?;
        if size + total - previous_size > 48_000_000 || size + scoped - previous_size > 12_000_000 {
            result = Extraction::default();
            state = "content_quota";
        }
    }
    let mut body = String::new();
    let mut spans = Vec::new();
    for (text, anchor) in result.chunks {
        let start = body.len();
        body.push_str(&text);
        spans.push(Span {
            start,
            end: body.len(),
            anchor,
        });
        body.push('\n');
    }
    let anchors = serde_json::to_string(&spans).map_err(|_| crate::sqlite::Error(11))?;
    db.transaction(|| {
        db.run(
            "UPDATE enrichments SET state=?3,body=?4,anchors=?5,fingerprint=?6,generation=generation+1
            WHERE id=?1 AND rev=?2 AND state='queued' AND EXISTS(
                SELECT 1 FROM files f JOIN roots r ON r.id=f.root
                WHERE f.id=?1 AND f.rev=?2 AND r.coverage!='revoked' AND f.path=?7)",
            &[Int(job.id), Int(job.rev), Text(state), Text(&body), Text(&anchors),
                Int(fingerprint), Blob(job.relative.as_os_str().as_bytes())],
        )?;
        if db.scalar("SELECT changes()", &[])? > 0 && !body.is_empty() {
            db.run("INSERT INTO changes(file_id) VALUES(?1)", &[Int(job.id)])?;
        }
        if let Some((start, end)) = job.window {
            db.run("DELETE FROM media_requests WHERE file=?1 AND rev=?2 AND start=?3 AND end=?4",
                &[Int(job.id), Int(job.rev), Int(start as i64), Int(end as i64)])?;
        }
        Ok(())
    })
}

use crate::{
    catalog::{self, Root, Storage},
    enrichment::Span,
    extract::Input,
    inference::{self, Space},
    linux::{self, Stamp},
    policy,
    sqlite::{
        self, Db, Result,
        Value::{Blob, Int, Text},
    },
    worker::Error,
};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS vector_jobs(
    file INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE, space INTEGER NOT NULL,
    rev INTEGER NOT NULL, generation INTEGER NOT NULL, fingerprint INTEGER NOT NULL,
    state TEXT NOT NULL, PRIMARY KEY(file,space)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS vectors(
    id INTEGER PRIMARY KEY AUTOINCREMENT, file INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    root TEXT NOT NULL REFERENCES roots(id) ON DELETE CASCADE, rev INTEGER NOT NULL,
    generation INTEGER NOT NULL, space INTEGER NOT NULL, fingerprint INTEGER NOT NULL,
    anchor INTEGER NOT NULL, offset INTEGER NOT NULL, end INTEGER NOT NULL,
    truncated INTEGER NOT NULL, vector BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS vectors_scope ON vectors(root,space,fingerprint,id);
CREATE INDEX IF NOT EXISTS vectors_file ON vectors(file,rev);
CREATE TRIGGER IF NOT EXISTS expire_vectors AFTER UPDATE OF rev ON files
WHEN new.rev<>old.rev BEGIN
    DELETE FROM vector_jobs WHERE file=new.id;
    DELETE FROM vectors WHERE file=new.id;
END;
CREATE TRIGGER IF NOT EXISTS expire_enriched_vectors AFTER UPDATE OF generation ON enrichments
WHEN old.generation<>new.generation BEGIN
    DELETE FROM vector_jobs WHERE file=new.id;
    DELETE FROM vectors WHERE file=new.id;
END;
";

const TEXT_CAP: i64 = 100_000;
const CLIP_CAP: i64 = 12_000;
const PARTITION_CAP: usize = 24_000;
const MAX_CANDIDATES: usize = 128;

fn channel(space: Space) -> i64 {
    if space == Space::Text {
        1
    } else {
        2
    }
}

struct Source {
    file: i64,
    rev: i64,
    generation: i64,
    relative: PathBuf,
    root: Root,
    stamp: Stamp,
    chunks: Vec<Chunk>,
}
struct Chunk {
    text: String,
    anchor: i64,
    offset: usize,
    end: usize,
}

impl Source {
    fn open(&self) -> Option<File> {
        let root = self.root.open().ok()?;
        if !policy::path_allowed(&root, &self.relative).ok()? {
            return None;
        }
        let file = linux::open_beneath(&root, &self.relative, false)
            .and_then(|f| linux::readable(&f))
            .ok()?;
        (Stamp::from(file.metadata().ok()?) == self.stamp).then_some(file)
    }
}

type Batch = (
    Space,
    i64,
    Vec<Source>,
    std::result::Result<inference::Output, Error>,
);
type Active = (mpsc::Receiver<Batch>, Arc<AtomicBool>, Vec<String>);

#[derive(Default)]
pub(crate) struct Indexer {
    active: Option<Active>,
    next_clip: bool,
    checked: Option<Instant>,
    failed: Option<Instant>,
    model_ids: [Option<i64>; 2],
}

impl Indexer {
    pub fn busy(&self) -> bool {
        self.active.is_some()
    }

    pub fn cancel(&self) {
        if let Some((_, token, _)) = &self.active {
            token.store(true, Ordering::Relaxed);
        }
    }

    pub fn step(
        &mut self,
        storage: &Storage,
        db: &Db,
        roots: &[Root],
        paused: bool,
    ) -> Result<bool> {
        if let Some((receive, token, scoped)) = &self.active {
            if paused
                || scoped
                    .iter()
                    .any(|id| !roots.iter().any(|r| r.id == *id && r.coverage != "revoked"))
            {
                token.store(true, Ordering::Relaxed);
            }
            match receive.try_recv() {
                Ok((space, fingerprint, sources, output)) => {
                    let discard = token.load(Ordering::Relaxed);
                    self.active = None;
                    if !discard && inference::fingerprint(&storage.dir, space) == Some(fingerprint)
                    {
                        if output.is_err() {
                            self.failed = Some(Instant::now());
                        }
                        persist(db, space, fingerprint, sources, output.ok())?;
                    }
                    return Ok(true);
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(false),
                Err(mpsc::TryRecvError::Disconnected) => self.active = None,
            }
        }
        if paused
            || self
                .checked
                .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
            || self
                .failed
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            return Ok(false);
        }
        self.checked = Some(Instant::now());
        let order = if self.next_clip {
            [Space::Clip, Space::Text]
        } else {
            [Space::Text, Space::Clip]
        };
        self.next_clip = !self.next_clip;
        for space in order {
            let Some(fingerprint) = inference::fingerprint(&storage.dir, space) else {
                continue;
            };
            let cap = if space == Space::Text {
                TEXT_CAP
            } else {
                CLIP_CAP
            };
            let slot = (channel(space) - 1) as usize;
            if self.model_ids[slot] != Some(fingerprint) {
                db.run(
                    "DELETE FROM vectors WHERE id IN (SELECT id FROM vectors
                    WHERE space=?1 AND fingerprint<>?2 LIMIT 2048)",
                    &[Int(channel(space)), Int(fingerprint)],
                )?;
                if db.scalar(
                    "SELECT EXISTS(SELECT 1 FROM vectors WHERE space=?1 AND fingerprint<>?2)",
                    &[Int(channel(space)), Int(fingerprint)],
                )? != 0
                {
                    return Ok(true);
                }
                db.run(
                    "DELETE FROM vector_jobs WHERE space=?1 AND fingerprint<>?2",
                    &[Int(channel(space)), Int(fingerprint)],
                )?;
                self.model_ids[slot] = Some(fingerprint);
            }
            if db.scalar(
                "SELECT count(*) FROM vectors WHERE space=?1",
                &[Int(channel(space))],
            )? >= cap
            {
                continue;
            }
            let sources = pending(db, roots, space, fingerprint)?;
            if sources.is_empty() {
                continue;
            }
            let scoped = sources.iter().map(|s| s.root.id.clone()).collect();
            let (send, receive) = mpsc::sync_channel(1);
            let token = Arc::new(AtomicBool::new(false));
            let cancelled = token.clone();
            let data = storage.dir.clone();
            std::thread::Builder::new()
                .name("atlas-vectors".into())
                .spawn(move || {
                    let stop = || cancelled.load(Ordering::Relaxed);
                    let deadline = Duration::from_secs(14);
                    let out = match space {
                        Space::Text => {
                            let texts = sources
                                .iter()
                                .flat_map(|s| s.chunks.iter().map(|c| c.text.clone()))
                                .collect::<Vec<_>>();
                            if texts.is_empty() {
                                Err(Error::Decode)
                            } else {
                                inference::text(&data, space, &texts, deadline, stop)
                            }
                        }
                        Space::Clip => image(&data, &sources[0], deadline, stop),
                    };
                    let _ = send.send((space, fingerprint, sources, out));
                })
                .map_err(|_| sqlite::Error(10))?;
            self.active = Some((receive, token, scoped));
            return Ok(true);
        }
        Ok(false)
    }
}

fn pending(db: &Db, roots: &[Root], space: Space, fingerprint: i64) -> Result<Vec<Source>> {
    let mut rows = db.prepare(
        "SELECT f.id,f.rev,f.path,f.dev,f.ino,f.size,f.mtime,f.ctime,f.root,f.kind,
         v.body,e.body,e.anchors,coalesce(e.generation,0)
         FROM files f JOIN roots r ON r.id=f.root JOIN revisions v ON v.id=f.id AND v.rev=f.rev
         LEFT JOIN enrichments e ON e.id=f.id AND e.rev=f.rev
         LEFT JOIN vector_jobs j ON j.file=f.id AND j.space=?1 AND j.fingerprint=?2
         WHERE j.file IS NULL AND r.coverage IN ('current','polling')
         AND (e.state IS NULL OR e.state<>'queued')
         AND ((?1=1 AND (v.body<>'' OR e.body<>'')) OR
              (?1=2 AND ((f.kind='image' AND f.ext IN ('png','jpg','jpeg','webp')) OR f.kind='video')))
         ORDER BY f.id LIMIT ?3",
    )?;
    rows.bind(&[
        Int(channel(space)),
        Int(fingerprint),
        Int(if space == Space::Text { 6 } else { 1 }),
    ])?;
    let mut sources = Vec::new();
    while rows.next()? {
        let root_id = rows.text(8);
        let Some(root) = roots.iter().find(|r| r.id == root_id) else {
            continue;
        };
        let mut chunks = Vec::new();
        if space == Space::Text {
            let original = rows.text(10);
            let enriched = rows.text(11);
            let spans: Vec<Span> = serde_json::from_str(&rows.text(12)).unwrap_or_default();
            for (index, span) in spans.into_iter().enumerate() {
                let Some(body) = enriched.get(span.start..span.end) else {
                    continue;
                };
                let end = body.floor_char_boundary(1600.min(body.len()));
                if !body[..end].trim().is_empty() {
                    chunks.push(Chunk {
                        text: body[..end].into(),
                        anchor: index as i64,
                        offset: 0,
                        end,
                    });
                }
                if chunks.len() >= 3 {
                    break;
                }
            }
            if !original.trim().is_empty() {
                let end = original.floor_char_boundary(1800.min(original.len()));
                chunks.push(Chunk {
                    text: original[..end].into(),
                    anchor: -1,
                    offset: 0,
                    end,
                });
            }
        } else {
            chunks.push(Chunk {
                text: String::new(),
                anchor: -1,
                offset: 0,
                end: 0,
            });
        }
        sources.push(Source {
            file: rows.int(0),
            rev: rows.int(1),
            generation: rows.int(13),
            relative: linux::path(rows.blob(2)).to_owned(),
            root: root.clone(),
            stamp: catalog::stamp(&rows, 3),
            chunks,
        });
    }
    Ok(sources)
}

fn image(
    data: &Path,
    source: &Source,
    timeout: Duration,
    cancel: impl Fn() -> bool,
) -> std::result::Result<inference::Output, Error> {
    let file = source.open().ok_or(Error::Cancelled)?;
    let input = Input {
        file: &file,
        deadline: Instant::now() + timeout,
        cancelled: &cancel,
    };
    let pixels = image_bytes(&input)?;
    inference::image(data, &pixels, timeout, cancel)
}

pub(crate) fn image_bytes(input: &Input<'_>) -> std::result::Result<Vec<u8>, Error> {
    input.decode(
        "/usr/bin/ffmpeg",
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
            "-an",
            "-sn",
            "-frames:v",
            "1",
            "-vf",
            "scale=1024:1024:force_original_aspect_ratio=decrease",
            "-threads",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            "png",
            "pipe:1",
        ],
        None,
        4 * 1024 * 1024,
    )
}

fn persist(
    db: &Db,
    space: Space,
    fingerprint: i64,
    sources: Vec<Source>,
    output: Option<inference::Output>,
) -> Result<()> {
    let success = output.is_some();
    let cap = if space == Space::Text {
        TEXT_CAP
    } else {
        CLIP_CAP
    };
    let mut embeddings = output
        .into_iter()
        .flat_map(|o| o.vectors.into_iter().zip(o.truncated));
    let space = channel(space);
    db.transaction(|| {
        let mut remaining = cap.saturating_sub(db.scalar("SELECT count(*) FROM vectors WHERE space=?1", &[Int(space)])?);
        for source in sources {
            let current = db.scalar(
                "SELECT EXISTS(SELECT 1 FROM files f JOIN roots r ON r.id=f.root
                LEFT JOIN enrichments e ON e.id=f.id WHERE f.id=?1 AND f.rev=?2
                AND coalesce(e.generation,0)=?3 AND r.coverage!='revoked')",
                &[Int(source.file), Int(source.rev), Int(source.generation)],
            )? != 0 && source.open().is_some();
            if !current {
                let _ = embeddings.by_ref().take(source.chunks.len()).count();
                continue;
            }
            db.run("DELETE FROM vectors WHERE file=?1 AND space=?2", &[Int(source.file), Int(space)])?;
            db.run("INSERT INTO vector_jobs VALUES(?1,?2,?3,?4,?5,?6)
                ON CONFLICT(file,space) DO UPDATE SET rev=excluded.rev,generation=excluded.generation,
                fingerprint=excluded.fingerprint,state=excluded.state",
                &[Int(source.file), Int(space), Int(source.rev), Int(source.generation), Int(fingerprint),
                Text(if success { "indexed" } else { "unavailable" })])?;
            for (chunk, (vector, truncated)) in source.chunks.into_iter().zip(embeddings.by_ref()) {
                if remaining == 0 {
                    break;
                }
                remaining -= 1;
                let bytes: Vec<_> = vector.into_iter().flat_map(f32::to_le_bytes).collect();
                db.run("INSERT INTO vectors(file,root,rev,generation,space,fingerprint,anchor,offset,end,truncated,vector)
                    VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                    &[Int(source.file), Text(&source.root.id), Int(source.rev), Int(source.generation),
                    Int(space), Int(fingerprint), Int(chunk.anchor), Int(chunk.offset as i64), Int(chunk.end as i64),
                    Int(truncated as i64), Blob(&bytes)])?;
            }
        }
        Ok(())
    })
}

pub(crate) static FOREGROUND: Mutex<()> = Mutex::new(());

pub(crate) fn candidates(
    storage: &Storage,
    db: &Db,
    roots: &[&Root],
    model: (Space, i64),
    query: &[f32],
    exact: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Vec<i64>, bool)> {
    let (space, fingerprint) = model;
    let mut scored = Vec::new();
    let mut partial = false;
    for root in roots {
        if cancelled() {
            break;
        }
        let params = &[Text(&root.id), Int(channel(space)), Int(fingerprint)];
        let mut stat = db.prepare("SELECT count(*),coalesce(max(id),0) FROM vectors WHERE root=?1 AND space=?2 AND fingerprint=?3")?;
        stat.bind(params)?;
        stat.next()?;
        let count = stat.int(0);
        let maxid = stat.int(1);
        partial |= count > PARTITION_CAP as i64;
        if count == 0 {
            continue;
        }
        let mut partition = Vec::new();
        if !exact && count > 128 && (count as usize) <= PARTITION_CAP {
            let directory = storage.cache.join("vectors");
            let key = format!("{}-{}", root.id, channel(space));
            let path = directory.join(format!("{key}.usearch"));
            let metadata = directory.join(format!("{key}.stamp"));
            let expected = format!("{fingerprint}:{count}:{maxid}");
            let options = usearch::IndexOptions {
                dimensions: space.dims(),
                metric: usearch::MetricKind::Cos,
                quantization: usearch::ScalarKind::F16,
                connectivity: 16,
                expansion_add: 64,
                expansion_search: 64,
                ..usearch::IndexOptions::default()
            };
            let load = || -> Option<usearch::Index> {
                let index = usearch::Index::new(&options).ok()?;
                if fs::read_to_string(&metadata).ok().as_deref() == Some(&expected)
                    && path.metadata().is_ok_and(|m| m.len() < 100_000_000)
                    && index.view(path.to_str()?).is_ok()
                {
                    return Some(index);
                }
                if !storage.room(40_000_000) {
                    return None;
                }
                index.reserve(count as usize).ok()?;
                read_partition(db, params, cancelled, |id, v| {
                    index.add(id as u64, &v).map_err(|_| sqlite::Error(11))
                })
                .ok()?;
                if cancelled() {
                    return None;
                }
                fs::create_dir_all(&directory).ok()?;
                let pending = directory.join(format!("{key}.tmp"));
                index.save(pending.to_str()?).ok()?;
                fs::rename(pending, &path).ok()?;
                fs::write(metadata, &expected).ok()?;
                Some(index)
            };
            if let Some(matches) = load().and_then(|index| index.search(query, MAX_CANDIDATES).ok())
            {
                partition.extend(
                    matches
                        .keys
                        .into_iter()
                        .zip(matches.distances)
                        .map(|(id, dist)| (id as i64, dist)),
                );
            }
        }
        if partition.is_empty() {
            read_partition(db, params, cancelled, |id, vector| {
                let inner: f32 = vector.iter().zip(query).map(|(a, b)| a * b).sum();
                partition.push((id, 1.0 - inner));
                Ok(())
            })?;
        }
        scored.extend(partition);
    }
    scored.sort_by(|(aid, a), (bid, b)| a.total_cmp(b).then_with(|| aid.cmp(bid)));
    let cap = if exact { 512 } else { MAX_CANDIDATES };
    Ok((
        scored.into_iter().take(cap).map(|(id, _)| id).collect(),
        partial,
    ))
}

fn read_partition(
    db: &Db,
    params: &[crate::sqlite::Value<'_>],
    cancelled: &dyn Fn() -> bool,
    mut use_vector: impl FnMut(i64, Vec<f32>) -> Result<()>,
) -> Result<()> {
    let mut rows = db.prepare(
        "SELECT id,vector FROM vectors WHERE root=?1 AND space=?2 AND fingerprint=?3
        ORDER BY id DESC LIMIT 24000",
    )?;
    rows.bind(params)?;
    while rows.next()? && !cancelled() {
        let blob = rows.blob(1);
        if blob.len() == 1536 || blob.len() == 2048 {
            let vector = blob
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect::<Vec<_>>();
            if vector.iter().all(|n| n.is_finite()) {
                use_vector(rows.int(0), vector)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantized_graph_keeps_the_flat_cosine_top_result_after_reopen() {
        let options = usearch::IndexOptions {
            dimensions: 160,
            metric: usearch::MetricKind::Cos,
            quantization: usearch::ScalarKind::F16,
            connectivity: 16,
            expansion_add: 64,
            expansion_search: 100,
            ..Default::default()
        };
        let index = usearch::Index::new(&options).unwrap();
        index.reserve(160).unwrap();
        let reference: Vec<_> = (0..160)
            .map(|index| {
                let mut vector = vec![0.0f32; 160];
                vector[index] = 1.0;
                vector
            })
            .collect();
        for (id, vector) in reference.iter().enumerate() {
            index.add(id as u64, vector).unwrap();
        }
        let query = &reference[73];
        let flat = reference
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| {
                let dot =
                    |vector: &[f32]| vector.iter().zip(query).map(|(x, y)| x * y).sum::<f32>();
                dot(a).total_cmp(&dot(b))
            })
            .unwrap()
            .0;
        let path =
            std::env::temp_dir().join(format!("atlas-usearch-{}", catalog::random_id().unwrap()));
        let file = path.to_str().unwrap();
        index.save(file).unwrap();
        let reopened = usearch::Index::new(&options).unwrap();
        reopened.view(file).unwrap();
        let result = reopened.search(query, 8).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(result.keys[0], flat as u64);
    }
}

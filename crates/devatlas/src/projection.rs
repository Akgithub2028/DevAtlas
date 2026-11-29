use crate::{
    catalog::{random_id, Storage},
    linux,
    service::{test_crash, RequestBudget},
    sqlite::{Db, Error, Result, Value::Int},
};
use std::{fs, path::Path};
use tantivy::{
    collector::{Collector, SegmentCollector},
    fastfield::Column,
    query::{BooleanQuery, Occur, Query, RangeQuery, TermQuery},
    schema::{
        Field, IndexRecordOption, NumericOptions, Schema, TextFieldIndexing, TextOptions, FAST,
        INDEXED, STRING, TEXT,
    },
    tokenizer::NgramTokenizer,
    Index, IndexReader, IndexWriter, ReloadPolicy, Score, Searcher, SegmentOrdinal, SegmentReader,
    TantivyDocument, Term,
};

const TRIGRAM: &str = "devatlas-trigram";
const WRITER_BYTES: usize = 19_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Clock {
    pub generation: i64,
    pub sequence: i64,
    pub seed: i64,
}

impl Clock {
    fn encode(self) -> String {
        format!(
            "devatlas-1:{}:{}:{}",
            self.generation, self.sequence, self.seed
        )
    }

    fn decode(payload: &str) -> Result<Self> {
        let mut fields = payload.split(':');
        if fields.next() != Some("devatlas-1") {
            return Err(Error(11));
        }
        let mut number = || fields.next().and_then(|v| v.parse().ok()).ok_or(Error(11));
        let generation = number()?;
        let sequence = number()?;
        let seed = number()?;
        if fields.next().is_some() || generation <= 0 || sequence < 0 || seed < -1 {
            return Err(Error(11));
        }
        Ok(Self {
            generation,
            sequence,
            seed,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Fields {
    pub id: Field,
    pub revision: Field,
    pub root: Field,
    pub name_exact: Field,
    pub path_prefix: Field,
    pub kind: Field,
    pub ext: Field,
    pub mtime: Field,
    pub has_body: Field,
    pub name: Field,
    pub path: Field,
    pub body: Field,
    pub symbols: Field,
    pub anchor_name: Field,
    pub literal: Field,
}

impl Fields {
    fn schema() -> (Schema, Self) {
        let mut schema = Schema::builder();
        let fields = Self {
            id: schema.add_u64_field("id", INDEXED | FAST),
            revision: schema.add_u64_field("revision", FAST),
            root: schema.add_text_field("root", STRING),
            name_exact: schema.add_text_field("name_exact", STRING),
            path_prefix: schema.add_text_field("path_prefix", STRING),
            kind: schema.add_text_field("kind", STRING),
            ext: schema.add_text_field("ext", STRING),
            mtime: schema.add_i64_field("mtime", NumericOptions::from(INDEXED | FAST)),
            has_body: schema.add_text_field("has_body", STRING),
            name: schema.add_text_field("name", TEXT),
            path: schema.add_text_field("path", TEXT),
            body: schema.add_text_field("body", TEXT),
            symbols: schema.add_text_field("symbols", TEXT),
            anchor_name: schema.add_text_field("anchor_name", STRING),
            literal: schema.add_text_field(
                "literal",
                TextOptions::default().set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer(TRIGRAM)
                        .set_index_option(IndexRecordOption::Basic),
                ),
            ),
        };
        (schema.build(), fields)
    }
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub searcher: Searcher,
    pub clock: Clock,
    pub fields: Fields,
}

pub(crate) struct Projector {
    reader: IndexReader,
    writer: IndexWriter,
    fields: Fields,
    clock: Clock,
}

impl Projector {
    pub fn open(storage: &Storage) -> Result<Self> {
        let path = storage.cache.join("tantivy");
        let active = path.join("meta.json").exists();
        let first = if active {
            Self::from_path(&path, false)
        } else {
            Err(Error(11))
        };
        let projector = match first {
            Ok(current) => current,
            Err(Error(11 | 26)) => {
                if !storage.room(2_000_000) && !active {
                    return Err(Error(13));
                }
                remove_projection(&path)?;
                fs::create_dir(&path).map_err(io_code)?;
                Self::from_path(&path, true)?
            }
            Err(err) => return Err(err),
        };
        projector.publish(storage);
        // The old fallback projection contains rebuildable data. The catalog and its
        // pending file changes remain the source of truth for an upgrade.
        for name in [
            "projection.sqlite",
            "projection.sqlite-wal",
            "projection.sqlite-shm",
        ] {
            match fs::remove_file(storage.cache.join(name)) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(io_code(err)),
            }
        }
        Ok(projector)
    }

    fn from_path(path: &Path, create: bool) -> Result<Self> {
        let (schema, fields) = Fields::schema();
        let index = if create {
            Index::create_in_dir(path, schema.clone()).map_err(index_code)?
        } else {
            Index::open_in_dir(path).map_err(index_code)?
        };
        if index.schema() != schema {
            return Err(Error(11));
        }
        index.tokenizers().register(
            TRIGRAM,
            NgramTokenizer::new(3, 3, false).map_err(index_code)?,
        );
        let mut writer = index
            .writer_with_num_threads::<TantivyDocument>(1, WRITER_BYTES)
            .map_err(index_code)?;
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        let clock = if create {
            let old = random_id().map_err(io_code)?;
            let hash = linux::digest(old.as_bytes());
            let generation = (i64::from_le_bytes(hash[..8].try_into().unwrap()) & i64::MAX).max(1);
            let initial = Clock {
                generation,
                sequence: 0,
                seed: 0,
            };
            commit(&mut writer, initial)?;
            initial
        } else {
            if !index.validate_checksum().map_err(index_code)?.is_empty() {
                return Err(Error(11));
            }
            let meta = index.load_metas().map_err(index_code)?;
            Clock::decode(meta.payload.as_deref().ok_or(Error(11))?)?
        };
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(index_code)?;
        Ok(Self {
            reader,
            writer,
            fields,
            clock,
        })
    }

    fn publish(&self, storage: &Storage) {
        let snapshot = Snapshot {
            searcher: self.reader.searcher(),
            clock: self.clock,
            fields: self.fields,
        };
        *storage.snapshot.write().unwrap() = Some(snapshot);
    }

    pub fn sequence(&self) -> i64 {
        self.clock.sequence
    }

    pub fn advance(&mut self, db: &Db, storage: &Storage, batch: i64) -> Result<bool> {
        let start = self.clock;
        let upper = db.scalar(
            "SELECT coalesce(max(seq),?1) FROM
            (SELECT seq FROM changes WHERE seq>?1 ORDER BY seq LIMIT ?2)",
            &[Int(start.sequence), Int(batch)],
        )?;
        if start.seed < 0 && start.sequence == upper {
            acknowledge(db, upper)?;
            return Ok(false);
        }
        let next = if start.seed >= 0 {
            db.scalar("SELECT coalesce(max(id),0) FROM (SELECT id FROM files WHERE id>?1 ORDER BY id LIMIT ?2)",
                &[Int(start.seed), Int(batch)])?
        } else {
            0
        };
        let range = [
            Int(start.sequence),
            Int(upper),
            Int(start.seed.max(0)),
            Int(next),
        ];
        let estimate = db.scalar(
            "SELECT coalesce(sum((length(CAST(r.body AS BLOB))+coalesce(length(CAST(e.body AS BLOB)),0))*16 + length(f.path)*6 + 128),0)
            FROM files f JOIN revisions r ON r.id=f.id AND r.rev=f.rev
            LEFT JOIN enrichments e ON e.id=f.id AND e.rev=f.rev
            WHERE f.id IN (SELECT file_id FROM changes WHERE seq>?1 AND seq<=?2
                UNION SELECT id FROM files WHERE id>?3 AND id<=?4)",
            &range,
        )?;
        if !storage.room(2_000_000 + estimate as u64) {
            // A smaller batch can still make progress for several large source files.
            return if batch > 16 {
                self.advance(db, storage, batch / 2)
            } else {
                Err(Error(13))
            };
        }
        let mut rows = db.prepare(
            "SELECT file_id FROM changes WHERE seq>?1 AND seq<=?2
            UNION SELECT id FROM files WHERE id>?3 AND id<=?4",
        )?;
        rows.bind(&range)?;
        let mut ids = Vec::new();
        while rows.next()? {
            ids.push(rows.int(0));
        }
        drop(rows);
        let updating = |projector: &mut Self| -> Result<()> {
            let mut doc = db.prepare(
                "SELECT f.root,f.name,f.shown,f.kind,f.ext,f.mtime,f.rev,
                CASE WHEN e.body<>'' THEN r.body || char(10) || e.body ELSE r.body END,e.anchors
                FROM files f JOIN revisions r ON r.id=f.id AND r.rev=f.rev
                LEFT JOIN enrichments e ON e.id=f.id AND e.rev=f.rev
                JOIN roots ON roots.id=f.root AND roots.coverage!='revoked' WHERE f.id=?1",
            )?;
            let f = projector.fields;
            for id in ids {
                projector
                    .writer
                    .delete_term(Term::from_field_u64(f.id, id as u64));
                doc.bind(&[Int(id)])?;
                if !doc.next()? {
                    continue;
                }
                let mut document = TantivyDocument::default();
                let path = doc.text(2);
                document.add_u64(f.id, id as u64);
                document.add_u64(f.revision, doc.int(6) as u64);
                document.add_text(f.root, doc.text(0));
                document.add_text(f.name_exact, doc.text(1));
                document.add_text(f.path_prefix, &path);
                for (index, _) in path.match_indices('/') {
                    document.add_text(f.path_prefix, &path[..index]);
                }
                let kind = doc.text(3);
                document.add_text(f.kind, &kind);
                document.add_text(f.ext, doc.text(4));
                document.add_i64(f.mtime, doc.int(5));
                document.add_text(f.name, doc.text(1));
                document.add_text(f.path, &path);
                let body = doc.text(7);
                if !body.is_empty() {
                    document.add_text(f.has_body, "yes");
                    document.add_text(f.literal, body.to_lowercase());
                    if kind == "code" {
                        document.add_text(f.symbols, identifiers(&body));
                    }
                    if kind == "code" || kind == "config" {
                        let spans =
                            serde_json::from_str::<Vec<crate::enrichment::Span>>(&doc.text(8))
                                .unwrap_or_default();
                        for span in spans {
                            let anchor = span.anchor;
                            document.add_text(
                                f.anchor_name,
                                format!("{}:{}", anchor.kind, anchor.symbol.to_lowercase()),
                            );
                        }
                    }
                    document.add_text(f.body, body);
                }
                projector
                    .writer
                    .add_document(document)
                    .map_err(index_code)?;
            }
            Ok(())
        };
        let clock = Clock {
            generation: start.generation,
            sequence: upper,
            seed: if next == 0 { -1 } else { next },
        };
        let applied = updating(self).and_then(|()| {
            if upper > start.sequence {
                test_crash("projection_before_commit");
            }
            commit(&mut self.writer, clock)
        });
        if let Err(error) = applied {
            self.writer.rollback().map_err(index_code)?;
            return Err(error);
        }
        if upper > start.sequence {
            test_crash("projection_after_commit");
        }
        self.refresh(storage)?;
        acknowledge(db, upper)?;
        Ok(start.seed >= 0 && next != 0 || start.sequence != upper)
    }

    fn refresh(&mut self, storage: &Storage) -> Result<()> {
        self.reader.reload().map_err(index_code)?;
        let metadata = self
            .reader
            .searcher()
            .index()
            .load_metas()
            .map_err(index_code)?;
        self.clock = Clock::decode(metadata.payload.as_deref().ok_or(Error(11))?)?;
        self.publish(storage);
        Ok(())
    }

    pub fn compact(&mut self, storage: &Storage) -> Result<bool> {
        let searcher = self.reader.searcher();
        let index = searcher.index();
        let mut segments = index.searchable_segment_metas().map_err(index_code)?;
        if segments.len() < 8 || !storage.room(storage.bytes().saturating_add(12_000_000)) {
            return Ok(false);
        }
        segments.sort_by_key(|seg| seg.num_docs());
        let group = segments
            .windows(8)
            .find(|group| group[7].num_docs() <= group[0].num_docs().max(16).saturating_mul(4));
        let Some(group) = group else { return Ok(false) };
        let ids: Vec<_> = group.iter().map(|seg| seg.id()).collect();
        let merging = self.writer.merge(&ids);
        test_crash("projection_compaction");
        merging.wait().map_err(index_code)?;
        drop(searcher);
        self.refresh(storage)?;
        self.writer
            .garbage_collect_files()
            .wait()
            .map_err(index_code)?;
        Ok(true)
    }
}

fn commit(writer: &mut IndexWriter, clock: Clock) -> Result<()> {
    let mut prepared = writer.prepare_commit().map_err(index_code)?;
    prepared.set_payload(&clock.encode());
    prepared.commit().map_err(index_code)?;
    Ok(())
}

fn acknowledge(db: &Db, sequence: i64) -> Result<()> {
    if db.scalar(
        "SELECT EXISTS(SELECT 1 FROM changes WHERE seq<=?1)",
        &[Int(sequence)],
    )? != 0
    {
        db.run("DELETE FROM changes WHERE seq<=?1", &[Int(sequence)])?;
    }
    Ok(())
}

pub(crate) fn remove_projection(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path).map_err(io_code),
        Ok(_) => Err(Error(21)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_code(err)),
    }
}

fn io_code(error: std::io::Error) -> Error {
    match error.raw_os_error() {
        Some(28 | 122) => Error(13),
        _ => Error(10),
    }
}

fn index_code(error: tantivy::TantivyError) -> Error {
    use tantivy::TantivyError;
    match error {
        TantivyError::IoError(error) => {
            if matches!(error.raw_os_error(), Some(28 | 122)) {
                Error(13)
            } else {
                Error(10)
            }
        }
        TantivyError::DataCorruption(_)
        | TantivyError::OpenDirectoryError(_)
        | TantivyError::OpenReadError(_) => Error(11),
        _ => Error(10),
    }
}

pub(crate) fn term(field: Field, text: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_text(field, text),
        IndexRecordOption::Basic,
    ))
}

pub(crate) fn numeric_range(
    low: std::ops::Bound<Term>,
    high: std::ops::Bound<Term>,
) -> Box<dyn Query> {
    Box::new(RangeQuery::new(low, high))
}

pub(crate) fn must(parts: Vec<Box<dyn Query>>) -> Box<dyn Query> {
    Box::new(BooleanQuery::new(
        parts.into_iter().map(|part| (Occur::Must, part)).collect(),
    ))
}

fn identifiers(body: &str) -> String {
    let mut out = String::new();
    for word in body.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if word.len() > 96 || word.is_empty() {
            continue;
        }
        if word.contains('_') {
            out.push_str(word);
            out.push(' ');
        }
        let mut previous = false;
        for ch in word.chars() {
            if ch.is_ascii_uppercase() && previous {
                out.push(' ');
            }
            out.push(ch.to_ascii_lowercase());
            previous = ch.is_ascii_lowercase();
        }
        out.push(' ');
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rank {
    pub score: u32,
    pub id: u64,
    pub revision: u64,
}

impl Rank {
    pub fn key(self) -> (u32, std::cmp::Reverse<u64>) {
        (self.score, std::cmp::Reverse(self.id))
    }
}

#[derive(Clone)]
pub(crate) struct Candidates {
    pub after: Option<(u32, std::cmp::Reverse<u64>)>,
    pub limit: usize,
    pub scored: bool,
    pub budget: RequestBudget,
}

pub(crate) struct SegmentCandidates {
    config: Candidates,
    ids: Column<u64>,
    revisions: Column<u64>,
    heap: std::collections::BinaryHeap<std::cmp::Reverse<(u32, std::cmp::Reverse<u64>, u64)>>,
    examined: usize,
    interrupted: bool,
}

impl Collector for Candidates {
    type Fruit = Vec<Rank>;
    type Child = SegmentCandidates;

    fn for_segment(
        &self,
        _: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        Ok(SegmentCandidates {
            config: self.clone(),
            ids: reader.fast_fields().u64("id")?,
            revisions: reader.fast_fields().u64("revision")?,
            heap: std::collections::BinaryHeap::new(),
            examined: 0,
            interrupted: false,
        })
    }

    fn requires_scoring(&self) -> bool {
        self.scored
    }

    fn merge_fruits(&self, segments: Vec<Vec<Rank>>) -> tantivy::Result<Vec<Rank>> {
        let mut ranks: Vec<_> = segments.into_iter().flatten().collect();
        ranks.sort_unstable_by_key(|rank| std::cmp::Reverse(rank.key()));
        ranks.truncate(self.limit);
        Ok(ranks)
    }
}

impl SegmentCollector for SegmentCandidates {
    type Fruit = Vec<Rank>;

    fn collect(&mut self, doc: u32, score: Score) {
        if self.interrupted {
            return;
        }
        self.examined += 1;
        if self.examined.is_multiple_of(256) && self.config.budget.expired() {
            self.interrupted = true;
            return;
        }
        let Some(id) = self.ids.first(doc) else {
            return;
        };
        let key = (
            if self.config.scored {
                score.max(0.0).to_bits()
            } else {
                0
            },
            std::cmp::Reverse(id),
        );
        if self.config.after.is_some_and(|after| key >= after) {
            return;
        }
        let row = std::cmp::Reverse((key.0, key.1, self.revisions.first(doc).unwrap_or_default()));
        if self.heap.len() < self.config.limit {
            self.heap.push(row);
        } else if let Some(mut lowest) = self.heap.peek_mut() {
            if row < *lowest {
                *lowest = row;
            }
        }
    }

    fn harvest(self) -> Self::Fruit {
        self.heap
            .into_iter()
            .map(
                |std::cmp::Reverse((score, std::cmp::Reverse(id), revision))| Rank {
                    score,
                    id,
                    revision,
                },
            )
            .collect()
    }
}

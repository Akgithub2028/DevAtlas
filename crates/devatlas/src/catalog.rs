use crate::{
    linux::{self, Stamp},
    policy,
    sqlite::{
        Db, Error, Result,
        Value::{Blob, Int, Text},
    },
};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MIGRATION: &str = "
CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value INTEGER NOT NULL);
INSERT OR IGNORE INTO settings VALUES('policy_generation',1),('watch_overflows',0);
CREATE TABLE IF NOT EXISTS workspaces(name TEXT PRIMARY KEY, uuid TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS roots(
    id TEXT PRIMARY KEY, workspace TEXT NOT NULL REFERENCES workspaces(name), path BLOB NOT NULL UNIQUE,
    dev INTEGER NOT NULL, ino INTEGER NOT NULL, birth INTEGER NOT NULL, poll INTEGER NOT NULL,
    scan_gen INTEGER NOT NULL DEFAULT 0, last_scan INTEGER NOT NULL DEFAULT 0,
    coverage TEXT NOT NULL DEFAULT 'pending', watched INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS jobs(
    root TEXT PRIMARY KEY REFERENCES roots(id) ON DELETE CASCADE,
    state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, updated INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS extraction_jobs(
    root TEXT NOT NULL REFERENCES roots(id) ON DELETE CASCADE, path BLOB NOT NULL,
    generation INTEGER NOT NULL, dev INTEGER NOT NULL, ino INTEGER NOT NULL, size INTEGER NOT NULL,
    mtime INTEGER NOT NULL, ctime INTEGER NOT NULL, state TEXT NOT NULL,
    PRIMARY KEY(root,path)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS files(
    id INTEGER PRIMARY KEY AUTOINCREMENT, root TEXT NOT NULL REFERENCES roots(id),
    path BLOB NOT NULL, name TEXT NOT NULL, shown TEXT NOT NULL, kind TEXT NOT NULL, ext TEXT NOT NULL,
    dev INTEGER NOT NULL, ino INTEGER NOT NULL, size INTEGER NOT NULL,
    mtime INTEGER NOT NULL, ctime INTEGER NOT NULL, seen INTEGER NOT NULL, rev INTEGER NOT NULL,
    UNIQUE(root,path)
);
CREATE INDEX IF NOT EXISTS files_scan ON files(root,seen,id);
CREATE TABLE IF NOT EXISTS revisions(
    id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE, rev INTEGER NOT NULL,
    state TEXT NOT NULL, hash BLOB NOT NULL, body TEXT NOT NULL, PRIMARY KEY(id,rev)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS revisions_body ON revisions(id,rev) WHERE body<>'';
CREATE TABLE IF NOT EXISTS changes(seq INTEGER PRIMARY KEY AUTOINCREMENT, file_id INTEGER NOT NULL);
CREATE TRIGGER IF NOT EXISTS file_add AFTER INSERT ON files BEGIN
    INSERT INTO changes(file_id) VALUES(new.id);
END;
CREATE TRIGGER IF NOT EXISTS file_change AFTER UPDATE OF rev ON files WHEN old.rev != new.rev BEGIN
    INSERT INTO changes(file_id) VALUES(new.id);
END;
CREATE TRIGGER IF NOT EXISTS file_remove AFTER DELETE ON files BEGIN
    INSERT INTO changes(file_id) VALUES(old.id);
END;
CREATE TABLE IF NOT EXISTS chunks(
    id INTEGER NOT NULL, rev INTEGER NOT NULL, start INTEGER NOT NULL, end INTEGER NOT NULL,
    line INTEGER NOT NULL, PRIMARY KEY(id,rev,start),
    FOREIGN KEY(id,rev) REFERENCES revisions(id,rev) ON DELETE CASCADE
) WITHOUT ROWID;
";

pub const INDEX_BYTES: u64 = 2_400_000_000;
pub const FREE_BYTES: u64 = 2_000_000_000;
pub const TEXT_LIMIT: usize = 192 * 1024;
const TEXT_POOL_BYTES: i64 = 72_000_000;
const ROOT_TEXT_BYTES: i64 = 24_000_000;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn random_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(linux::hex(&bytes))
}

#[derive(Clone, Debug)]
pub struct Root {
    pub id: String,
    pub workspace: String,
    pub path: PathBuf,
    pub dev: i64,
    pub ino: i64,
    pub birth: i64,
    pub poll: bool,
    pub notebook_outputs: bool,
    pub shell_search: bool,
    pub(crate) git_metadata: Option<crate::git::Grant>,
    pub(crate) git_history_limit: usize,
    pub generation: i64,
    pub last_scan: i64,
    pub coverage: String,
    pub watched: i64,
    pub job: String,
}

impl Root {
    pub fn open(&self) -> io::Result<File> {
        let file = linux::open_root(&self.path)?;
        let meta = file.metadata()?;
        if meta.dev() as i64 != self.dev
            || meta.ino() as i64 != self.ino
            || (self.birth != 0 && linux::birth(&file) != self.birth)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "root identity changed",
            ));
        }
        Ok(file)
    }
}

#[derive(Clone)]
pub struct Storage {
    pub dir: PathBuf,
    pub cache: PathBuf,
    pub limit: u64,
    pub(crate) enrichment_pause: std::sync::Arc<std::sync::RwLock<&'static str>>,
    pub(crate) write_paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) snapshot: std::sync::Arc<std::sync::RwLock<Option<crate::projection::Snapshot>>>,
}

impl Storage {
    pub fn bytes(&self) -> u64 {
        linux::directory_bytes(&self.dir) + linux::directory_bytes(&self.cache)
    }

    pub fn room(&self, reserve: u64) -> bool {
        if self.bytes().saturating_add(reserve) > self.limit {
            return false;
        }
        #[cfg(feature = "pipe-tests")]
        if std::env::var_os("DEVATLAS_TEST_DISPOSABLE_VOLUME").is_some() {
            return true;
        }
        linux::space(&self.dir) >= FREE_BYTES + reserve
            && linux::space(&self.cache) >= FREE_BYTES + reserve
    }

    pub(crate) fn read(&self) -> Result<Db> {
        let db = Db::open(&self.dir.join("catalog.sqlite"), false)?;
        db.exec("PRAGMA query_only=ON")?;
        Ok(db)
    }

    pub(crate) fn writer(&self) -> Result<Db> {
        let db = Db::open(&self.dir.join("catalog.sqlite"), true)?;
        let version = db.scalar("PRAGMA user_version", &[])?;
        if version > 15 {
            return Err(Error(17));
        }
        db.exec(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
                 PRAGMA wal_autocheckpoint=256; PRAGMA journal_size_limit=4194304",
        )?;
        db.transaction(|| {
            db.exec(MIGRATION)?;
            if version < 2 {
                db.exec("ALTER TABLE revisions ADD COLUMN hash_algorithm TEXT NOT NULL DEFAULT 'sha256';
                         PRAGMA user_version=2")?;
            }
            if version < 5 {
                db.exec("ALTER TABLE roots ADD COLUMN notebook_outputs INTEGER NOT NULL DEFAULT 0")?;
            }
            if version < 6 {
                db.exec("DROP TRIGGER IF EXISTS enrich_new; DROP TRIGGER IF EXISTS enrich_changed")?;
                db.exec(crate::enrichment::SCHEMA)?;
            }
            if version < 7 {
                db.exec(crate::git::SCHEMA)?;
            }
            if version < 8 {
                db.exec(crate::vectors::SCHEMA)?;
            }
            if version < 9 {
                db.exec("ALTER TABLE roots ADD COLUMN shell_search INTEGER NOT NULL DEFAULT 0;
                    PRAGMA user_version=9")?;
            }
            if version < 10 {
                db.exec("DROP TRIGGER IF EXISTS enrich_new; DROP TRIGGER IF EXISTS enrich_changed")?;
                db.exec(crate::enrichment::SCHEMA)?;
                db.exec("PRAGMA user_version=10")?;
            }
            if version < 11 {
                db.exec("ALTER TABLE roots ADD COLUMN git_path BLOB NOT NULL DEFAULT X'';
                    ALTER TABLE roots ADD COLUMN git_dev INTEGER NOT NULL DEFAULT 0;
                    ALTER TABLE roots ADD COLUMN git_ino INTEGER NOT NULL DEFAULT 0;
                    ALTER TABLE roots ADD COLUMN git_birth INTEGER NOT NULL DEFAULT 0;
                    PRAGMA user_version=11")?;
            }
            if version < 12 {
                db.exec("ALTER TABLE roots ADD COLUMN git_history_limit INTEGER NOT NULL DEFAULT 1000;
                    PRAGMA user_version=12")?;
            }
            if version < 13 {
                db.exec(crate::lsp::SCHEMA)?;
            }
            if version < 14 {
                db.exec(crate::media_ranges::SCHEMA)?;
                db.exec("PRAGMA user_version=14")?;
            }
            if version < 15 {
                db.exec(crate::community::TIMELINE_SCHEMA)?;
                db.exec("ALTER TABLE history ADD COLUMN author_time INTEGER;
                    PRAGMA user_version=15")?;
            }
            Ok(())
        })?;
        db.exec(
            "UPDATE jobs SET state='queued' WHERE state IN ('leased','retryable');
                 UPDATE extraction_jobs SET state='queued' WHERE state='leased'",
        )?;
        Ok(db)
    }

    pub(crate) fn snapshot(&self) -> Result<crate::projection::Snapshot> {
        self.snapshot.read().unwrap().clone().ok_or(Error(5))
    }
}

pub(crate) fn stamp_by_path(
    db: &Db,
    root: &str,
    path: &Path,
    revision: i64,
) -> Result<Option<Stamp>> {
    let mut row = db.prepare(
        "SELECT dev,ino,size,mtime,ctime FROM files WHERE root=?1 AND path=?2 AND rev=?3",
    )?;
    row.bind(&[Text(root), Blob(path.as_os_str().as_bytes()), Int(revision)])?;
    Ok(if row.next()? {
        Some(stamp(&row, 0))
    } else {
        None
    })
}

pub(crate) fn roots(db: &Db) -> Result<Vec<Root>> {
    let mut stmt = db.prepare(
        "SELECT r.id,r.workspace,r.path,r.dev,r.ino,r.birth,r.poll,r.scan_gen,
        r.last_scan,r.coverage,r.watched,coalesce(j.state,'queued'),r.notebook_outputs,r.shell_search,r.git_path,r.git_dev,r.git_ino,r.git_birth,r.git_history_limit FROM roots r
        LEFT JOIN jobs j ON r.id=j.root ORDER BY r.id LIMIT 64",
    )?;
    let mut out = Vec::new();
    while stmt.next()? {
        out.push(Root {
            id: stmt.text(0),
            workspace: stmt.text(1),
            path: linux::path(stmt.blob(2)).to_path_buf(),
            dev: stmt.int(3),
            ino: stmt.int(4),
            birth: stmt.int(5),
            poll: stmt.int(6) != 0,
            generation: stmt.int(7),
            last_scan: stmt.int(8),
            coverage: stmt.text(9),
            watched: stmt.int(10),
            job: stmt.text(11),
            notebook_outputs: stmt.int(12) != 0,
            shell_search: stmt.int(13) != 0,
            git_history_limit: stmt.int(18).clamp(1, 2000) as usize,
            git_metadata: (!stmt.blob(14).is_empty()).then(|| crate::git::Grant {
                path: linux::path(stmt.blob(14)).to_owned(),
                dev: stmt.int(15),
                ino: stmt.int(16),
                birth: stmt.int(17),
            }),
        });
    }
    Ok(out)
}

pub(crate) fn add_root(db: &Db, root: &Root) -> Result<()> {
    let workspace_id = random_id().map_err(|_| Error(10))?;
    db.transaction(|| {
        db.run(
            "INSERT OR IGNORE INTO workspaces VALUES(?1,?2)",
            &[Text(&root.workspace), Text(&workspace_id)],
        )?;
        db.run(
            "INSERT INTO roots(id,workspace,path,dev,ino,birth,poll,notebook_outputs) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            &[
                Text(&root.id),
                Text(&root.workspace),
                Blob(root.path.as_os_str().as_bytes()),
                Int(root.dev),
                Int(root.ino),
                Int(root.birth),
                Int(root.poll as i64),
                Int(root.notebook_outputs as i64),
            ],
        )?;
        db.run(
            "INSERT INTO jobs(root,state,updated) VALUES(?1,'queued',?2)",
            &[Text(&root.id), Int(now())],
        )?;
        db.exec("UPDATE settings SET value=value+1 WHERE key='policy_generation'")
    })
}

pub(crate) fn state(
    db: &Db,
    root: &str,
    coverage: &str,
    job: &str,
    watches: i64,
    complete: bool,
) -> Result<()> {
    db.transaction(|| {
        db.run("UPDATE roots SET coverage=?2,watched=?3,last_scan=CASE WHEN ?4 THEN ?5 ELSE last_scan END WHERE id=?1",
           &[Text(root), Text(coverage), Int(watches), Int(complete as i64), Int(now())])?;
        db.run("UPDATE jobs SET state=?2,updated=?3,attempts=attempts+CASE WHEN ?2='leased' THEN 1 ELSE 0 END WHERE root=?1",
           &[Text(root), Text(job), Int(now())])
    })
}

pub(crate) fn bump_policy(db: &Db) -> Result<()> {
    db.exec("UPDATE settings SET value=value+1 WHERE key='policy_generation'")
}

pub(crate) fn revoke(db: &Db, root: &str) -> Result<()> {
    // Deletion is scoped to catalog rows. The workspace filesystem is untouched.
    db.transaction(|| {
        db.run(
            "UPDATE roots SET coverage='revoked' WHERE id=?1",
            &[Text(root)],
        )?;
        db.run(
            "UPDATE jobs SET state='cancelled' WHERE root=?1",
            &[Text(root)],
        )?;
        bump_policy(db)
    })
}

pub(crate) fn purge_revoke(db: &Db, root: &str) -> Result<bool> {
    db.transaction(|| {
        db.run(
            "DELETE FROM files WHERE id IN
                (SELECT id FROM files WHERE root=?1 ORDER BY id LIMIT 1024)",
            &[Text(root)],
        )?;
        let left = db.scalar(
            "SELECT EXISTS(SELECT 1 FROM files WHERE root=?1)",
            &[Text(root)],
        )? != 0;
        if !left {
            db.run(
                "DELETE FROM roots WHERE id=?1 AND coverage='revoked'",
                &[Text(root)],
            )?;
        }
        Ok(!left)
    })
}

pub(crate) struct ScanEntry {
    pub relative: PathBuf,
    pub stamp: Stamp,
    pub name: String,
    pub shown: String,
    pub kind: &'static str,
    pub ext: String,
    pub state: &'static str,
    pub text: String,
    pub digest: Vec<u8>,
}

impl ScanEntry {
    pub fn new(relative: PathBuf, stamp: Stamp) -> Self {
        let kind = policy::kind(&relative);
        let name = relative
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let shown = relative.to_string_lossy().to_lowercase();
        let ext = relative
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        Self {
            relative,
            stamp,
            name,
            shown,
            kind,
            ext,
            state: "metadata",
            text: String::new(),
            digest: Vec::new(),
        }
    }

    pub fn extract(&mut self, file: &File, budget: &mut i64) -> io::Result<()> {
        if !policy::body_allowed(self.kind) {
            linux::readable(file)?;
            return Ok(());
        }
        if self.stamp.size > TEXT_LIMIT as i64 {
            self.state = "oversize";
            linux::readable(file)?;
            return Ok(());
        }
        if self.stamp.size > *budget {
            self.state = "content_quota";
            linux::readable(file)?;
            return Ok(());
        }
        let bytes = linux::read_bounded(file, TEXT_LIMIT)?;
        if self.stamp != Stamp::from(file.metadata()?) || bytes.len() as i64 != self.stamp.size {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "file changed while reading",
            ));
        }
        self.digest = linux::digest(&bytes).to_vec();
        if bytes.contains(&0)
            || bytes.starts_with(b"-----BEGIN ") && bytes.windows(12).any(|w| w == b"PRIVATE KEY-")
        {
            self.state = "binary_or_private";
        } else if let Ok(text) = String::from_utf8(bytes) {
            *budget -= text.len() as i64;
            self.text = text;
            self.state = "indexed";
        } else {
            self.state = "invalid_encoding";
        }
        Ok(())
    }
}

pub(crate) fn body_budget(db: &Db, root: &str) -> Result<i64> {
    let total = db.scalar(
        "SELECT coalesce(sum(length(CAST(body AS BLOB))),0) FROM revisions WHERE body<>''",
        &[],
    )?;
    let current = db.scalar(
        "SELECT coalesce(sum(length(CAST(r.body AS BLOB))),0)
        FROM revisions r INDEXED BY revisions_body JOIN files f ON r.id=f.id AND r.rev=f.rev
        WHERE r.body<>'' AND f.root=?1",
        &[Text(root)],
    )?;
    Ok((TEXT_POOL_BYTES - total)
        .min(ROOT_TEXT_BYTES - current)
        .max(0))
}

/// Record the expected file version before opening content. A restart reconciles queued
/// leases against the approved filesystem, so no job can apply a stale body.
pub(crate) fn lease_reads<'a>(
    db: &Db,
    root: &Root,
    generation: i64,
    entries: impl Iterator<Item = &'a ScanEntry>,
) -> Result<()> {
    db.transaction(|| {
        let mut lease = db.prepare("INSERT INTO extraction_jobs VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'leased')
          ON CONFLICT(root,path) DO UPDATE SET generation=excluded.generation,dev=excluded.dev,
          ino=excluded.ino,size=excluded.size,mtime=excluded.mtime,ctime=excluded.ctime,state='leased'")?;
        for entry in entries {
            let stamp = entry.stamp;
            lease.run(&[Text(&root.id), Blob(entry.relative.as_os_str().as_bytes()), Int(generation),
                Int(stamp.dev), Int(stamp.ino), Int(stamp.size), Int(stamp.mtime), Int(stamp.ctime)])?;
        }
        Ok(())
    })
}

pub(crate) fn finish_scan(db: &Db, root: &Root, generation: i64) -> Result<()> {
    db.run(
        "DELETE FROM extraction_jobs WHERE root=?1 AND generation<=?2",
        &[Text(&root.id), Int(generation)],
    )
}

pub(crate) fn save(db: &Db, root: &Root, generation: i64, entries: &[ScanEntry]) -> Result<()> {
    db.transaction(|| {
        let mut find = db.prepare("SELECT f.id,dev,ino,size,mtime,ctime,f.rev,
            (length(r.hash)=0 OR r.hash_algorithm='blake3')
            FROM files f JOIN revisions r ON r.id=f.id AND r.rev=f.rev WHERE f.root=?1 AND f.path=?2")?;
        let mut insert = db.prepare("INSERT INTO files(root,path,name,shown,kind,ext,dev,ino,size,mtime,ctime,seen,rev)
              VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,1)")?;
        let mut change = db.prepare("UPDATE files SET name=?2,shown=?3,kind=?4,ext=?5,dev=?6,ino=?7,
              size=?8,mtime=?9,ctime=?10,seen=?11,rev=rev+1 WHERE id=?1")?;
        let mut seen = db.prepare("UPDATE files SET seen=?2 WHERE id=?1 AND seen<>?2")?;
        let mut revision = db.prepare("INSERT INTO revisions(id,rev,state,hash,body,hash_algorithm)
            VALUES(?1,?2,?3,?4,?5,'blake3')")?;
        let mut prune = db.prepare("DELETE FROM revisions WHERE id=?1 AND rev<>?2")?;
        let mut chunk = db.prepare("INSERT INTO chunks VALUES(?1,?2,?3,?4,?5)")?;
        let mut acknowledge = db.prepare("DELETE FROM extraction_jobs WHERE root=?1 AND path=?2
            AND generation=?3 AND dev=?4 AND ino=?5 AND size=?6 AND mtime=?7 AND ctime=?8")?;
        for entry in entries {
            let bytes = entry.relative.as_os_str().as_bytes();
            find.bind(&[Text(&root.id), Blob(bytes)])?;
            let existing = if find.next()? {
                Some((find.int(0), stamp(&find, 1), find.int(6), find.int(7) != 0))
            } else { None };
            let stamp = entry.stamp;
            let (id, rev) = if let Some((id, previous, rev, current_digest)) = existing {
                if previous == stamp && current_digest {
                    seen.run(&[Int(id), Int(generation)])?;
                    continue;
                }
                change.run(&[Int(id), Text(&entry.name), Text(&entry.shown), Text(entry.kind),
                    Text(&entry.ext), Int(stamp.dev), Int(stamp.ino), Int(stamp.size), Int(stamp.mtime),
                    Int(stamp.ctime), Int(generation)])?;
                (id, rev + 1)
            } else {
                insert.run(&[Text(&root.id), Blob(bytes), Text(&entry.name), Text(&entry.shown),
                    Text(entry.kind), Text(&entry.ext), Int(stamp.dev), Int(stamp.ino), Int(stamp.size),
                    Int(stamp.mtime), Int(stamp.ctime), Int(generation)])?;
                (db.last_id(), 1)
            };
            revision.run(&[Int(id), Int(rev), Text(entry.state), Blob(&entry.digest), Text(&entry.text)])?;
            if !entry.text.is_empty() {
                let mut start = 0;
                let mut line = 1;
                let mut next_line = 1;
                let mut end = 0;
                for part in entry.text.split_inclusive('\n') {
                    end += part.len();
                    next_line += 1;
                    if end - start >= 8192 {
                        chunk.run(&[Int(id), Int(rev), Int(start as i64), Int(end as i64), Int(line)])?;
                        start = end;
                        line = next_line;
                    }
                }
                if end > start {
                    chunk.run(&[Int(id), Int(rev), Int(start as i64), Int(end as i64), Int(line)])?;
                }
            }
            if rev > 1 {
                prune.run(&[Int(id), Int(rev)])?;
            }
            if policy::body_allowed(entry.kind) {
                acknowledge.run(&[Text(&root.id), Blob(bytes), Int(generation), Int(stamp.dev),
                    Int(stamp.ino), Int(stamp.size), Int(stamp.mtime), Int(stamp.ctime)])?;
            }
        }
        crate::service::test_crash("catalog_before_commit");
        Ok(())
    })?;
    crate::service::test_crash("catalog_after_commit");
    Ok(())
}

pub(crate) fn stamp(stmt: &crate::sqlite::Stmt<'_>, idx: i32) -> Stamp {
    Stamp {
        dev: stmt.int(idx),
        ino: stmt.int(idx + 1),
        size: stmt.int(idx + 2),
        mtime: stmt.int(idx + 3),
        ctime: stmt.int(idx + 4),
    }
}

pub(crate) fn known(db: &Db, root: &str, path: &Path, stamp: Stamp) -> Result<bool> {
    let mut stmt = db.prepare(
        "SELECT dev,ino,size,mtime,ctime FROM files f
        JOIN revisions r ON r.id=f.id AND r.rev=f.rev
        WHERE f.root=?1 AND f.path=?2 AND (length(r.hash)=0 OR r.hash_algorithm='blake3')",
    )?;
    stmt.bind(&[Text(root), Blob(path.as_os_str().as_bytes())])?;
    Ok(stmt.next()? && self::stamp(&stmt, 0) == stamp)
}

/// Preserve an identity only for a kernel-paired rename with matching inode and version metadata.
pub(crate) fn move_file(db: &Db, root: &str, from: &Path, to: &Path, current: Stamp) -> Result<()> {
    let mut stmt =
        db.prepare("SELECT id,dev,ino,size,mtime,ctime FROM files WHERE root=?1 AND path=?2")?;
    stmt.bind(&[Text(root), Blob(from.as_os_str().as_bytes())])?;
    if !stmt.next()? {
        return Ok(());
    }
    let old = stamp(&stmt, 1);
    let id = stmt.int(0);
    drop(stmt);
    if current.dev != old.dev
        || current.ino != old.ino
        || current.mtime != old.mtime
        || current.size != old.size
    {
        return Ok(());
    }
    db.transaction(|| {
        db.run(
            "DELETE FROM files WHERE root=?1 AND path=?2",
            &[Text(root), Blob(to.as_os_str().as_bytes())],
        )?;
        db.run(
            "UPDATE files SET path=?2,ctime=-9223372036854775808 WHERE id=?1",
            &[Int(id), Blob(to.as_os_str().as_bytes())],
        )
    })
}

pub(crate) fn drop_file(db: &Db, root: &str, relative: &Path) -> Result<()> {
    let scope = &[Text(root), Blob(relative.as_os_str().as_bytes())];
    db.transaction(|| {
        db.run(
            "DELETE FROM extraction_jobs WHERE root=?1 AND path=?2",
            scope,
        )?;
        db.run("DELETE FROM files WHERE root=?1 AND path=?2", scope)
    })
}

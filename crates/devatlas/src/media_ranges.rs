use crate::{
    catalog::Storage,
    ipc::Request,
    linux,
    search::{self, Failure, Result},
    sqlite::{
        Db,
        Value::{Blob, Int, Text},
    },
};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS media_requests(
    file INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    rev INTEGER NOT NULL, start INTEGER NOT NULL, end INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS expire_media_request AFTER UPDATE OF rev ON files
WHEN old.rev<>new.rev BEGIN
    DELETE FROM media_requests WHERE file=new.id;
END;
";

pub(crate) fn queue(storage: &Storage, db: &Db, request: &Request) -> Result<()> {
    let length = request.end_ms.saturating_sub(request.start_ms);
    if length == 0 || length > 60_000 || request.end_ms > 86_400_000 {
        return Err(Failure(
            "invalid_request",
            "request a media interval of up to 60 seconds within the first 24 hours",
        ));
    }
    let hit = search::get_hit(storage, request)?
        .hits
        .into_iter()
        .next()
        .filter(|hit| matches!(hit.kind.as_str(), "audio" | "video"))
        .ok_or(Failure(
            "invalid_request",
            "choose an approved audio or video result",
        ))?;
    let roots = crate::catalog::roots(db)?;
    let root = roots
        .iter()
        .find(|root| root.id == hit.root && root.coverage != "revoked")
        .ok_or(Failure("permission_denied", "media root is unavailable"))?;
    let relative = linux::path(&hit.path)
        .strip_prefix(&root.path)
        .map_err(|_| Failure("permission_denied", "media result is outside the root"))?;
    use std::os::unix::ffi::OsStrExt;
    let mut row = db.prepare("SELECT id FROM files WHERE path=?1 AND root=?2 AND rev=?3")?;
    row.bind(&[
        Blob(relative.as_os_str().as_bytes()),
        Text(&root.id),
        Int(hit.revision as i64),
    ])?;
    if !row.next()? {
        return Err(Failure("stale_revision", "media file changed"));
    }
    let id = row.int(0);
    drop(row);
    db.transaction(|| {
        db.run(
            "INSERT INTO media_requests VALUES(?1,?2,?3,?4)
          ON CONFLICT(file) DO UPDATE SET rev=excluded.rev,start=excluded.start,end=excluded.end",
            &[
                Int(id),
                Int(hit.revision as i64),
                Int(request.start_ms as i64),
                Int(request.end_ms as i64),
            ],
        )?;
        db.run(
            "UPDATE enrichments SET state='queued' WHERE id=?1 AND rev=?2",
            &[Int(id), Int(hit.revision as i64)],
        )
    })?;
    Ok(())
}

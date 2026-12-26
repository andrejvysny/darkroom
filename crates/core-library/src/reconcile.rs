//! Reconcile the catalog against the filesystem: flip vanished images to `missing`, and resurrect
//! `missing` rows whose file has reappeared. Used on launch and after debounced FS-watcher events.

use crate::error::LibError;
use core_db::rusqlite::{params, Connection};

/// Counts of what a reconcile pass changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileStats {
    /// `present` rows whose file is gone → flipped to `missing`.
    pub now_missing: usize,
    /// `missing` rows whose file reappeared → flipped to `present`.
    pub restored: usize,
}

/// Distinguish an unplugged source or a replacement from a transient I/O failure.
/// The original row remains the recovery identity in every case.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceStatus {
    Verified,
    Missing,
    Replaced,
    Unavailable,
}

impl SourceStatus {
    pub fn check(path: &std::path::Path, hash: &str, cache: &mut core_raw::WarmSource) -> Self {
        match cache.check(path, hash) {
            Ok(()) => Self::Verified,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Self::Replaced,
            Err(_) => Self::Unavailable,
        }
    }

    pub fn transition(self, status: &str) -> Option<&'static str> {
        match (self, status) {
            (Self::Verified, "missing") => Some("present"),
            (Self::Missing | Self::Replaced, "present") => Some("missing"),
            _ => None,
        }
    }
}

/// Standalone scan. Hosts with a shared connection capture the same four columns,
/// release the catalog mutex for the file checks and condition the update on all four.
pub fn reconcile(conn: &Connection) -> Result<ReconcileStats, LibError> {
    let rows = {
        let mut stmt =
            conn.prepare("SELECT id,path,status,lower(hex(content_hash)) FROM images")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        rows.collect::<core_db::rusqlite::Result<Vec<_>>>()?
    };
    let changes: Vec<_> = rows
        .into_iter()
        .filter_map(|(id, path, status, hash)| {
            let new = SourceStatus::check(
                std::path::Path::new(&path),
                &hash,
                &mut core_raw::WarmSource::default(),
            )
            .transition(&status)?;
            Some((id, path, status, hash, new))
        })
        .collect();
    let mut stats = ReconcileStats::default();
    let tx = conn.unchecked_transaction()?;
    for (id, path, status, hash, new) in changes {
        if tx.execute("UPDATE images SET status=?1 WHERE id=?2 AND path=?3 AND status=?4 AND lower(hex(content_hash))=?5",params![new,id,path,status,hash])?==0 {continue;}
        if new == "present" {
            crate::outbox::reset_outbox_schedule(&tx, Some(id))?;
            stats.restored += 1;
        } else {
            stats.now_missing += 1;
        }
    }
    tx.commit()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_db::Db;

    fn insert(db: &Db, path: &str, status: &str) {
        db.conn
            .execute(
                "INSERT INTO images(content_hash, file_size, path, original_filename, status, imported_at)
                 VALUES(?1, 1, ?2, ?3, ?4, 0)",
                params![&core_raw::content_hash(b"x")[..], path, path, status],
            )
            .unwrap();
    }

    #[test]
    fn flips_missing_and_restores() {
        let db = Db::open_in_memory().unwrap();
        let dir = std::env::temp_dir();
        let present_file = dir.join("darkroom_reconcile_present.tmp");
        std::fs::write(&present_file, b"x").unwrap();
        let gone = dir.join("darkroom_reconcile_gone_nonexistent.tmp");
        let _ = std::fs::remove_file(&gone);

        insert(&db, present_file.to_str().unwrap(), "present"); // unchanged
        insert(&db, gone.to_str().unwrap(), "present"); // -> missing
        insert(&db, present_file.to_str().unwrap(), "missing"); // -> restored

        let stats = reconcile(&db.conn).unwrap();
        assert_eq!(stats.now_missing, 1);
        assert_eq!(stats.restored, 1);

        let _ = std::fs::remove_file(&present_file);
    }
}

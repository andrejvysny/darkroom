//! Catalog backup: a `VACUUM INTO` snapshot to a timestamped file, with rotation to keep only
//! the newest `keep` copies. `VACUUM INTO` also compacts (no WAL/shm alongside it), so a backup
//! doubles as a clean single-file copy of the catalog.

use crate::DbError;
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const PREFIX: &str = "catalog-";
/// Pre-upgrade safety snapshots (see [`backup_pre_upgrade`]). Shares the [`PREFIX`] spelling but is
/// deliberately excluded from rotation and from [`backups`].
const PRE_PREFIX: &str = "catalog-pre-";
const SUFFIX: &str = ".db";

/// Snapshot `conn` into `<backups_dir>/catalog-<UTC stamp>.db`, then delete backups beyond the
/// newest `keep`. Returns the new file's path.
pub fn backup_now(conn: &Connection, backups_dir: &Path, keep: usize) -> Result<PathBuf, DbError> {
    std::fs::create_dir_all(backups_dir)?;

    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%9f");
    let dest = backups_dir.join(format!("{PREFIX}{stamp}{SUFFIX}"));
    vacuum_into(conn, &dest)?;
    rotate(backups_dir, keep.max(1), &dest)?;
    Ok(dest)
}

/// Snapshot `conn` into `<backups_dir>/catalog-pre-v{version}-<UTC stamp>.db` and return its path.
///
/// The safety copy taken BEFORE a schema upgrade (see `Db::open_with_upgrade_backup`). Unlike
/// rotated backups it is never deleted: the pre-upgrade copy is the only way back if a migration
/// turns out to be wrong, and rotating it away on the next manual backup would throw that away. It
/// is likewise invisible to [`backups`] — it is not a restore point the UI can offer (opening it
/// would just re-run the same migrations) and must not be mistaken for today's daily backup.
pub fn backup_pre_upgrade(
    conn: &Connection,
    backups_dir: &Path,
    version: i64,
) -> Result<PathBuf, DbError> {
    std::fs::create_dir_all(backups_dir)?;
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%9f");
    let dest = backups_dir.join(format!("{PRE_PREFIX}v{version}-{stamp}{SUFFIX}"));
    vacuum_into(conn, &dest)?;
    Ok(dest)
}

/// `VACUUM INTO` a single-file snapshot at `dest`.
fn vacuum_into(conn: &Connection, dest: &Path) -> Result<(), DbError> {
    let dir = dest
        .parent()
        .ok_or_else(|| std::io::Error::other("Backup requires a directory"))?;
    // SQLite accepts an existing zero-length file. Own it exclusively and
    // never unlink another operation's staging or final file on failure.
    let part = tempfile::Builder::new()
        .prefix(".darkroom-backup-")
        .suffix(".part")
        .tempfile_in(dir)?;
    let path = part
        .path()
        .to_str()
        .ok_or_else(|| std::io::Error::other("Invalid UTF-8 backup path"))?;
    conn.execute("VACUUM INTO ?1", [path])?;
    part.as_file().sync_all()?;
    verify_snapshot(
        part.path(),
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))?,
    )?;
    part.persist_noclobber(dest).map_err(|e| e.error)?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn verify_snapshot(path: &Path, expected: i64) -> Result<(), DbError> {
    // Check an independent connection so success proves the snapshot alone
    // opens. Never run migrations on the recovery copy.
    let copy = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if check != "ok" {
        return Err(DbError::Corrupt(check));
    }
    let version: i64 = copy.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != expected {
        return Err(DbError::Corrupt("Backup schema mismatch".into()));
    }
    if copy.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(DbError::Corrupt("Invalid reference in backup".into()));
    }
    Ok(())
}

/// Existing backups under `backups_dir`, newest first by mtime. Empty if the directory is
/// missing (never backed up yet) rather than an error.
pub fn backups(backups_dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(backups_dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, SystemTime)> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| is_backup_file(p))
        .filter_map(|p| {
            let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
            Some((p, mtime))
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.1));
    files
}

/// Delete backups beyond the newest `keep`. Sorted by filename (descending) rather than mtime —
/// the fixed-width timestamp format sorts identically, and this stays correct even if a copy's
/// mtime is touched (e.g. by a file-sync tool) after it was written.
fn rotate(backups_dir: &Path, keep: usize, latest: &Path) -> Result<(), DbError> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(backups_dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| is_backup_file(p))
        .collect();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    files.retain(|p| p != latest);
    for stale in files.into_iter().skip(keep - 1) {
        let _ = std::fs::remove_file(stale);
    }
    Ok(())
}

fn is_backup_file(p: &Path) -> bool {
    if !p.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Some(name) = p
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(PREFIX))
        .and_then(|n| n.strip_suffix(SUFFIX))
    else {
        return false;
    };
    let Some((date, time)) = name.split_once('-') else {
        return false;
    };
    // Original second-resolution names and new nanosecond stamps only.
    date.len() == 8
        && matches!(time.len(), 6 | 15)
        && date.bytes().chain(time.bytes()).all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_now_rotates_and_produces_a_valid_db() {
        let root = std::env::temp_dir().join(format!("dr_core_db_backup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let conn = Connection::open(root.join("source.db")).unwrap();
        conn.execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (1);")
            .unwrap();

        let backups_dir = root.join("backups");
        backup_now(&conn, &backups_dir, 1).unwrap();
        let second = backup_now(&conn, &backups_dir, 1).unwrap();

        let kept = backups(&backups_dir);
        assert_eq!(kept.len(), 1, "keep=1 must leave exactly one backup file");
        assert_eq!(kept[0].0, second);

        // The remaining file opens as a valid, intact sqlite db.
        let check = Connection::open(&second).unwrap();
        let count: i64 = check
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn independent_read_only_connection_can_back_up_a_live_wal_catalog() {
        let root = std::env::temp_dir().join(format!("dr_read_backup_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("catalog.db");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE test(value INTEGER); INSERT INTO test VALUES(7);").unwrap();
        let reader =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let backup = backup_now(&reader, &root.join("backups"), 1).unwrap();
        let check = Connection::open(backup).unwrap();
        assert_eq!(
            check
                .query_row("SELECT value FROM test", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            7
        );
        drop(check);
        drop(reader);
        drop(writer);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn backups_of_missing_dir_is_empty() {
        let missing =
            std::env::temp_dir().join(format!("dr_core_db_backup_missing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        assert!(backups(&missing).is_empty());
    }
}

#[cfg(test)]
mod recovery {
    use super::*;
    use crate::Db;
    use rusqlite::OpenFlags;

    #[test]
    fn backup_collision_and_failed_vacuum_preserve_valid_copy_and_unowned_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_in_memory().unwrap();
        let path = backup_now(&db.conn, dir.path(), 1).unwrap();
        let original = std::fs::read(&path).unwrap();
        let part = path.with_extension("db.part");
        let other = dir.path().join("catalog-user.db");
        std::fs::write(&part, b"other process").unwrap();
        std::fs::write(&other, b"other catalog").unwrap();
        assert!(vacuum_into(&db.conn, &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        db.conn.execute_batch("BEGIN").unwrap();
        assert!(backup_now(&db.conn, dir.path(), 1).is_err());
        db.conn.execute_batch("ROLLBACK").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(backups(dir.path()).len(), 1);
        backup_now(&db.conn, dir.path(), 1).unwrap();
        assert_eq!(std::fs::read(&part).unwrap(), b"other process");
        assert_eq!(std::fs::read(&other).unwrap(), b"other catalog");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn invalid_foreign_key_never_replaces_a_good_backup() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_in_memory().unwrap();
        let valid = backup_now(&db.conn, dir.path(), 1).unwrap();
        db.conn
            .execute_batch(
                "PRAGMA foreign_keys=OFF; INSERT INTO ratings_flags(image_id,stars) VALUES(999,5)",
            )
            .unwrap();
        assert!(matches!(
            backup_now(&db.conn, dir.path(), 1),
            Err(DbError::Corrupt(_))
        ));
        assert_eq!(backups(dir.path())[0].0, valid);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn live_wal_restores_edits_and_pending_mirror_independently_of_rotation() {
        let tmp = tempfile::tempdir().unwrap();
        let live = tmp.path().join("catalog.db");
        let dir = tmp.path().join("backup's");
        let db = Db::open(&live).unwrap();
        let safety = backup_pre_upgrade(&db.conn, &dir, 27).unwrap();
        db.conn
            .execute_batch(
                r#"PRAGMA wal_autocheckpoint=0;
           BEGIN;
           INSERT INTO images(id,path,original_filename,content_hash,file_size,status,imported_at)
             VALUES(7,'shot.cr3','shot.cr3',zeroblob(32),9,'present',1);
           INSERT INTO edits(image_id,params,process_version,updated_at,revision)
             VALUES(7,'{"exposure":1.5}',6,55,2);
           INSERT INTO sidecar_outbox(image_id,edit_revision,path,content_hash,enqueued_at)
             SELECT id,2,path,content_hash,56 FROM images;
           COMMIT;"#,
            )
            .unwrap();
        assert!(live.with_extension("db-wal").metadata().unwrap().len() > 0);
        let reader = Connection::open_with_flags(&live, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let a = backup_now(&reader, &dir, 7).unwrap();
        let b = backup_now(&reader, &dir, 1).unwrap();
        assert!(safety.exists() && b.exists() && !a.exists());
        let target = tmp.path().join("restored");
        std::fs::create_dir(&target).unwrap();
        let path = target.join("catalog.db");
        std::fs::copy(&b, &path).unwrap();
        db.conn.execute("DELETE FROM images", []).unwrap();
        let restored = Db::open(&path).unwrap();
        verify_snapshot(&path, 27).unwrap();
        let saved:(String,i64,String)=restored.conn.query_row(
            "SELECT e.params,o.edit_revision,i.path FROM edits e JOIN images i ON i.id=e.image_id JOIN sidecar_outbox o ON o.image_id=i.id AND o.content_hash=i.content_hash AND o.path=i.path AND o.edit_revision=e.revision",
            [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(saved, (r#"{"exposure":1.5}"#.into(), 2, "shot.cr3".into()));
    }
}

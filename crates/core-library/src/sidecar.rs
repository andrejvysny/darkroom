//! Per-image sidecar files (`<raw>.json`) — the durable, portable record of edit intent: develop
//! params + rating/flag/label + keywords, written next to each RAW. With sidecars the catalog
//! becomes a rebuildable CACHE: delete `catalog.db`, rescan, and the edits come back.
//!
//! - Write path: every mutating command re-emits the affected image's sidecar (best-effort, atomic).
//! - Read path: indexing a fresh/blank row (incl. a full rebuild) hydrates its sidecar back into the
//!   catalog. Rebuild also preserves catalog changes and pending mirror intents.
//!
//! The develop params are stored as opaque JSON (the `edits.params` blob). The model validates
//! support before applying or rewriting them. No conversion to a different process version.

use crate::error::LibError;
use crate::index::now_epoch;
use crate::query::ImageRow;
use core_db::rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Sidecar on-disk schema version (bump on an incompatible shape change).
pub const SIDECAR_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SidecarRating {
    pub stars: i64,
    pub flag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Sidecar {
    pub schema_version: u32,
    /// Hex content hash — lets a moved/renamed RAW be re-matched to its sidecar.
    pub content_hash: String,
    /// Opaque develop params JSON (the `edits.params` blob). `None` = no edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub develop: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_version: Option<i64>,
    pub rating: SidecarRating,
    pub keywords: Vec<String>,
    /// When this sidecar was last written (epoch seconds).
    pub updated_at: i64,
}

/// A sidecar gathered from the catalog, plus its destination — everything needed to write the file
/// with no database access, so the DB lock can be released first.
#[derive(Debug, Clone)]
pub struct SidecarWrite {
    pub path: PathBuf,
    pub sidecar: Sidecar,
}

/// `<raw path>.json` — the sidecar location for an image's RAW path.
pub fn sidecar_path(image_path: &str) -> PathBuf {
    PathBuf::from(format!("{image_path}.json"))
}

/// Keep the original JSON value intact. The model determines whether this build
/// understands every field before either hydration or a catalog-driven rewrite.
pub fn validate(sc: &Sidecar, expected_hash: &str) -> Result<(), LibError> {
    use core_model::document::{EditDocument, ReadStatus};
    if sc.schema_version != SIDECAR_SCHEMA_VERSION {
        return Err(LibError::Other(format!(
            "Unsupported sidecar schema {}. Preserve the file for recovery.",
            sc.schema_version
        )));
    }
    if sc.content_hash.len() != 64
        || !sc.content_hash.bytes().all(|b| b.is_ascii_hexdigit())
        || !sc.content_hash.eq_ignore_ascii_case(expected_hash)
    {
        return Err(LibError::Other(
            "Sidecar identity does not match this photo. Check the original before restoring."
                .into(),
        ));
    }
    if !(0..=5).contains(&sc.rating.stars)
        || !matches!(sc.rating.flag.as_str(), "none" | "pick" | "reject")
        || !matches!(
            sc.rating.color_label.as_deref(),
            None | Some("red" | "yellow" | "green" | "blue" | "purple")
        )
        || sc
            .keywords
            .iter()
            .any(|name| name.trim().is_empty() || name.contains('\0'))
    {
        return Err(LibError::Other(
            "Invalid sidecar rating, label or keyword".into(),
        ));
    }
    match (&sc.develop, sc.process_version) {
        (None, None) => Ok(()),
        (Some(value), Some(version))
            if EditDocument::read(serde_json::to_string(value)?, version).status()
                == &ReadStatus::Supported =>
        {
            Ok(())
        }
        _ => Err(LibError::Other(
            "Unreadable or unsupported develop edit. Recover it before mirroring.".into(),
        )),
    }
}

/// Keep the validated file open across staging. A second worker may have
/// already published exactly this state, including on a restart after a crash.
pub enum Destination {
    Vacant,
    Current(crate::trash::FileIdentity),
    Replace(crate::trash::FileIdentity),
}

impl Destination {
    /// Complete a checked write. A false result means the destination changed
    /// during staging. Dropping the owned temporary also cleans up on retry.
    pub fn publish(self, path: &Path, staged: Option<tempfile::TempPath>) -> std::io::Result<bool> {
        match (self, staged) {
            (Self::Current(file), None) => return Ok(file.matches(path)),
            (Self::Replace(file), Some(part)) if file.matches(path) => {
                part.persist(path).map_err(|e| e.error)?;
            }
            (Self::Vacant, Some(part)) => match part.persist_noclobber(path) {
                Ok(()) => {}
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
                Err(e) => return Err(e.error),
            },
            _ => return Ok(false),
        }
        Ok(true)
    }
}

pub fn check_destination(path: &Path, next: &Sidecar) -> Result<Destination, LibError> {
    let identity = match crate::trash::FileIdentity::capture(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Destination::Vacant),
        Err(e) => return Err(e.into()),
    };
    let mut old = read_checked(path)?
        .ok_or_else(|| LibError::Other("Sidecar changed during validation".into()))?;
    validate(&old, &next.content_hash)?;
    if old.develop.is_some() && next.develop.is_none() {
        return Err(LibError::Other("Existing sidecar has adjustments missing from the catalog. Recover them before writing.".into()));
    }
    old.updated_at = next.updated_at;
    Ok(if old == *next {
        Destination::Current(identity)
    } else {
        Destination::Replace(identity)
    })
}

fn read_checked(path: &Path) -> Result<Option<Sidecar>, LibError> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(meta) if !meta.is_file() => {
            return Err(LibError::Other("Sidecar must be a regular file".into()))
        }
        Ok(_) => {}
    }
    Ok(Some(serde_json::from_slice(&std::fs::read(path)?)?))
}

/// Build the sidecar for one image from the current catalog state.
fn build_sidecar(conn: &Connection, row: &ImageRow) -> Result<Sidecar, LibError> {
    let edit: Option<(String, i64)> = conn
        .query_row(
            "SELECT params, process_version FROM edits WHERE image_id = ?1",
            params![row.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (develop, process_version) = match &edit {
        Some((json, pv)) => (
            Some(serde_json::from_str::<serde_json::Value>(json)?),
            Some(*pv),
        ),
        None => (None, None),
    };
    let keywords = crate::keywords::keywords_for_image(conn, row.id)?
        .into_iter()
        .map(|k| k.name)
        .collect();
    let sidecar = Sidecar {
        schema_version: SIDECAR_SCHEMA_VERSION,
        content_hash: row.content_hash.clone(),
        develop,
        process_version,
        rating: SidecarRating {
            stars: row.stars,
            flag: row.flag.clone(),
            color_label: row.color_label.clone(),
        },
        keywords,
        updated_at: now_epoch(),
    };
    validate(&sidecar, &row.content_hash)?;
    Ok(sidecar)
}

/// Build the sidecar struct for `image_id` from the catalog (`None` if the row is gone). For tests.
pub fn gather(conn: &Connection, image_id: i64) -> Result<Option<Sidecar>, LibError> {
    match crate::query::image_by_id(conn, image_id)? {
        Some(row) => Ok(Some(build_sidecar(conn, &row)?)),
        None => Ok(None),
    }
}

/// Gather `image_id`'s sidecar and its destination path (`None` when the row is gone). Needs the
/// connection; does no filesystem work.
pub fn sidecar_snapshot(
    conn: &Connection,
    image_id: i64,
) -> Result<Option<SidecarWrite>, LibError> {
    let Some(row) = crate::query::image_by_id(conn, image_id)? else {
        return Ok(None);
    };
    let sidecar = build_sidecar(conn, &row)?;
    Ok(Some(SidecarWrite {
        path: sidecar_path(&row.path),
        sidecar,
    }))
}

/// Atomically write a previously gathered snapshot. No database access — safe to call with the DB
/// lock released.
pub fn write_snapshot(w: &SidecarWrite) -> Result<(), LibError> {
    write_to_path(&w.path, &w.sidecar)
}

/// A unique, hidden sibling of `dest` for staging a sidecar write: `.<name>.<pid>-<n>.tmp` in the
/// same directory (so the final rename never crosses a filesystem). Unique per process and per call,
/// so concurrent stagings for different — or the same — destinations never collide.
pub fn staging_path(dest: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dest.with_file_name(format!(".{name}.{}-{n}.tmp", std::process::id()))
}

/// Serialize `w.sidecar` into a NEW file at `w.path` (`create_new`: never clobbers anything) and
/// flush it. This is the staging half of an atomic sidecar write — the caller picks a unique path
/// ([`staging_path`]), then publishes with `std::fs::rename` under whatever fence it needs. No
/// database access and no locks: serialization and disk I/O happen here, outside any gate.
pub fn write_staged(w: &SidecarWrite) -> Result<(), LibError> {
    use std::io::Write;
    let json = serde_json::to_vec_pretty(&w.sidecar)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&w.path)?;
    let written = file.write_all(&json).and_then(|()| file.sync_all());
    if let Err(error) = written {
        drop(file);
        let _ = std::fs::remove_file(&w.path);
        return Err(error.into());
    }
    Ok(())
}

fn write_to_path(path: &Path, sc: &Sidecar) -> Result<(), LibError> {
    let destination = check_destination(path, sc)?;
    let staged = if matches!(destination, Destination::Current(_)) {
        None
    } else {
        let staged = SidecarWrite {
            path: staging_path(path),
            sidecar: sc.clone(),
        };
        write_staged(&staged)?;
        Some(tempfile::TempPath::try_from_path(staged.path)?)
    };
    if destination.publish(path, staged)? {
        Ok(())
    } else {
        Err(LibError::Other("Sidecar changed during publication".into()))
    }
}

/// Gather + atomically write `image_id`'s sidecar next to its RAW. Callers treat this as best-effort
/// (log-and-continue) — a sidecar failure must never block or fail the catalog write.
pub fn write_sidecar(conn: &Connection, image_id: i64) -> Result<(), LibError> {
    let Some(w) = sidecar_snapshot(conn, image_id)? else {
        return Ok(());
    };
    let source = w.path.with_extension("");
    crate::trash::verified_identity(&source, &w.sidecar.content_hash)?;
    write_snapshot(&w)
}

/// Read + parse the sidecar for a RAW path, or `None` if absent/unreadable.
pub fn read_sidecar(image_path: &str) -> Option<Sidecar> {
    let bytes = std::fs::read(sidecar_path(image_path)).ok()?;
    serde_json::from_slice::<Sidecar>(&bytes).ok()
}

/// Keep the exact serialized file alongside the validated snapshot for a no-replace copy.
pub fn verified_copy(path: &Path, hash: &str) -> Result<Option<(Sidecar, Vec<u8>)>, LibError> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(meta) if !meta.is_file() => {
            return Err(LibError::Other("Sidecar must be a regular file".into()))
        }
        Ok(_) => {}
    }
    let bytes = std::fs::read(path)?;
    let sc = serde_json::from_slice(&bytes)?;
    validate(&sc, hash)?;
    Ok(Some((sc, bytes)))
}

/// Apply a sidecar's state into the catalog for `image_id` (edit + rating + keywords). Additive for
/// keywords (never removes); overwrites the edit + rating.
pub fn apply(conn: &Connection, image_id: i64, sc: &Sidecar) -> Result<(), LibError> {
    let row = crate::query::image_by_id(conn, image_id)?
        .ok_or_else(|| LibError::Other("Missing sidecar target".into()))?;
    validate(sc, &row.content_hash)?;
    // The indexer calls this inside its own transaction. A nested savepoint rolls
    // back the entire payload even if the caller elects to skip a bad sidecar.
    conn.execute_batch("SAVEPOINT apply_sidecar")?;
    let result = apply_validated(conn, image_id, sc).and_then(|()| {
        conn.execute_batch("RELEASE apply_sidecar")
            .map_err(Into::into)
    });
    if result.is_err() {
        conn.execute_batch("ROLLBACK TO apply_sidecar; RELEASE apply_sidecar")?;
    }
    result
}

fn apply_validated(conn: &Connection, image_id: i64, sc: &Sidecar) -> Result<(), LibError> {
    let now = now_epoch();
    if let Some(dev) = &sc.develop {
        let json = serde_json::to_string(dev)?;
        crate::edits::set_edit(conn, image_id, sc.process_version.unwrap_or(1), &json, now)?;
    }
    crate::cull::set_rating(conn, image_id, sc.rating.stars)?;
    crate::cull::set_flag(conn, image_id, &sc.rating.flag)?;
    crate::cull::set_label(conn, image_id, sc.rating.color_label.as_deref())?;
    for name in &sc.keywords {
        crate::keywords::add_keyword_to_image(conn, image_id, name)?;
    }
    Ok(())
}

/// If a sidecar exists for `image_path` and the catalog row is still "blank" (no edit, default
/// rating, no keywords — e.g. just inserted, or a full catalog rebuild), apply it. Returns whether
/// it applied. Only blank rows are hydrated so an in-app change is never clobbered by a stale sidecar.
pub fn hydrate_if_blank(
    conn: &Connection,
    image_id: i64,
    image_path: &str,
) -> Result<bool, LibError> {
    let Some(sc) = read_checked(&sidecar_path(image_path))? else {
        return Ok(false);
    };
    hydrate_snapshot(conn, image_id, image_path, &sc)
}

/// Import already read and validated this payload while staging outside the catalog lock.
pub fn hydrate_snapshot(
    conn: &Connection,
    image_id: i64,
    image_path: &str,
    sc: &Sidecar,
) -> Result<bool, LibError> {
    let Some(row) = crate::query::image_by_id(conn, image_id)? else {
        return Ok(false);
    };
    if row.path != image_path {
        return Err(LibError::Other(
            "Sidecar path changed before hydration".into(),
        ));
    }
    let pending: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sidecar_outbox WHERE image_id=?1)",
        [image_id],
        |r| r.get(0),
    )?;
    let blank = !pending
        && row.edited_at.is_none()
        && row.stars == 0
        && row.flag == "none"
        && row.color_label.is_none()
        && crate::keywords::keywords_for_image(conn, image_id)?.is_empty();
    if !blank {
        return Ok(false);
    }
    apply(conn, image_id, sc)?;
    Ok(true)
}

fn present_image_paths(conn: &Connection) -> Result<Vec<(i64, String)>, LibError> {
    let mut stmt = conn.prepare("SELECT id, path FROM images WHERE status='present'")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<core_db::rusqlite::Result<Vec<_>>>()?)
}

/// Restore only blank rows whose actual media still match the sidecar.
pub fn rebuild_from_sidecars(conn: &Connection) -> Result<usize, LibError> {
    let mut n = 0;
    for (id, path) in present_image_paths(conn)? {
        if let Some(sc) = read_checked(&sidecar_path(&path))? {
            crate::trash::verified_identity(Path::new(&path), &sc.content_hash)?;
            n += usize::from(hydrate_snapshot(conn, id, &path, &sc)?);
        }
    }
    Ok(n)
}

/// Write sidecars for every present image (migrate an existing catalog onto sidecars). Returns count.
pub fn write_all_sidecars(conn: &Connection) -> Result<usize, LibError> {
    let mut n = 0;
    for (id, _) in present_image_paths(conn)? {
        write_sidecar(conn, id)?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_db::Db;

    fn insert_blank_image(conn: &Connection, hash: &[u8; 32], path: &str) -> i64 {
        conn.execute(
            "INSERT INTO images(content_hash, file_size, path, original_filename, status, imported_at)
             VALUES(?1, 0, ?2, 'x.cr3', 'present', 0)",
            params![&hash[..], path],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn roundtrip_write_then_rebuild_restores_state() {
        let dir = std::env::temp_dir().join(format!("dr_sidecar_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("IMG_1.CR3");
        std::fs::write(&raw, b"original").unwrap();
        let hash = core_raw::content_hash(b"original");
        let raw_str = raw.display().to_string();

        let db = Db::open_in_memory().unwrap();
        let conn = &db.conn;
        let id = insert_blank_image(conn, &hash, &raw_str);

        // Set some state, then write the sidecar.
        crate::cull::set_rating(conn, id, 4).unwrap();
        crate::cull::set_flag(conn, id, "pick").unwrap();
        crate::edits::set_edit(conn, id, 2, r#"{"exposure":1.5}"#, 100).unwrap();
        crate::keywords::add_keyword_to_image(conn, id, "sunset").unwrap();
        write_sidecar(conn, id).unwrap();
        assert!(sidecar_path(&raw_str).exists(), "sidecar file should exist");

        // Simulate "delete catalog, rescan": fresh in-memory DB, re-insert a blank row, hydrate.
        let db2 = Db::open_in_memory().unwrap();
        let conn2 = &db2.conn;
        let id2 = insert_blank_image(conn2, &hash, &raw_str);
        let applied = hydrate_if_blank(conn2, id2, &raw_str).unwrap();
        assert!(applied, "blank row with a sidecar should hydrate");

        let row = crate::query::image_by_id(conn2, id2).unwrap().unwrap();
        assert_eq!(row.stars, 4);
        assert_eq!(row.flag, "pick");
        assert!(row.edited_at.is_some(), "develop edit should be restored");
        let kws = crate::keywords::keywords_for_image(conn2, id2).unwrap();
        assert_eq!(kws.len(), 1);
        assert_eq!(kws[0].name, "sunset");

        // A non-blank row is NOT clobbered by hydrate_if_blank.
        crate::cull::set_rating(conn2, id2, 1).unwrap();
        assert!(!hydrate_if_blank(conn2, id2, &raw_str).unwrap());
        assert_eq!(
            crate::query::image_by_id(conn2, id2)
                .unwrap()
                .unwrap()
                .stars,
            1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

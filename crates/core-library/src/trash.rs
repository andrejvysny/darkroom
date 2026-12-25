//! Sending catalogued files to the OS Trash and dropping their rows.
//!
//! Shared by individual Trash, Delete Rejected, Move and duplicate resolution.
//! Absence on its own is never evidence of a successful OS action.

use crate::error::LibError;
use core_db::rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

/// A trash context that deletes silently and without involving Finder. On macOS the `trash` crate's
/// default `DeleteMethod::Finder` shells out to `osascript`/Finder per call — playing the Trash
/// sound, spawning a subprocess and pulling Finder forward (a white WKWebView repaint). Deleting N
/// files would otherwise fire that N times. `NsFileManager` trashes silently and directly; files
/// remain recoverable from the Trash (sans one-click "Put Back").
pub fn make_trash_ctx() -> trash::TrashContext {
    #[allow(unused_mut)]
    let mut ctx = trash::TrashContext::default();
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        ctx.set_delete_method(DeleteMethod::NsFileManager);
    }
    ctx
}

/// Outcome of a trash pass. `hashes` are hex content-hashes of the removed images so the caller can
/// GC orphaned thumbnails (re-checking presence first — another row may share the hash).
#[derive(Debug, Default, Clone)]
pub struct TrashOutcome {
    /// Files trashed *and* rows removed.
    pub trashed: usize,
    /// Files that could not be trashed (permissions, locked volume); their rows were left intact.
    pub failed: usize,
    /// Trashed file whose row was repointed or replaced before finalize; the row was left untouched.
    pub changed: usize,
    pub hashes: Vec<String>,
    pub errors: Vec<String>,
}

/// One file the catalog intends to trash, as it was when planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashTarget {
    pub id: i64,
    pub path: String,
    pub hash_hex: String,
}

/// Brief lock: snapshot (id, path, content hash) for each id; ids without a row are skipped.
pub fn plan_trash(conn: &Connection, ids: &[i64]) -> Result<Vec<TrashTarget>, LibError> {
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        let row: Option<(String, Vec<u8>)> = conn
            .query_row(
                "SELECT path, content_hash FROM images WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((path, hash)) = row {
            out.push(TrashTarget {
                id,
                path,
                hash_hex: hex_lower(&hash),
            });
        }
    }
    Ok(out)
}

impl TrashTarget {
    /// Check under a short catalog lock, after hashing and immediately before removal.
    pub fn current(&self, conn: &Connection) -> bool {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM images WHERE id=?1 AND path=?2
            AND lower(hex(content_hash))=?3 AND status='present')",
            params![self.id, self.path, self.hash_hex],
            |r| r.get(0),
        )
        .unwrap_or(false)
    }
}

/// Keep a handle open across hashing. A path rebound to a different file cannot
/// reuse the original inode while the handle remains open.
#[derive(Debug)]
pub struct FileIdentity {
    handle: same_file::Handle,
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileIdentity {
    pub fn capture(path: &Path) -> std::io::Result<Self> {
        let m = path.symlink_metadata()?;
        if !m.is_file() {
            return Err(std::io::Error::other("Not a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if m.nlink() != 1 {
                return Err(std::io::Error::other("Ambiguous hard link"));
            }
        }
        Ok(Self {
            handle: same_file::Handle::from_path(path)?,
            len: m.len(),
            modified: m.modified()?,
            #[cfg(unix)]
            changed: {
                use std::os::unix::fs::MetadataExt;
                (m.ctime(), m.ctime_nsec())
            },
        })
    }

    pub fn matches(&self, path: &Path) -> bool {
        Self::capture(path).is_ok_and(|other| {
            // The original mtime can be restored by a copying application.
            #[cfg(unix)]
            if self.changed != other.changed {
                return false;
            }
            self.handle == other.handle && self.len == other.len && self.modified == other.modified
        })
    }
    pub fn verify(&self, path: &Path, hash: &str) -> std::io::Result<()> {
        core_raw::verify_file(path, hash)?;
        if !self.matches(path) {
            return Err(std::io::Error::other("File changed during verification"));
        }
        Ok(())
    }
}

pub fn verified_identity(path: &Path, hash: &str) -> std::io::Result<FileIdentity> {
    let id = FileIdentity::capture(path)?;
    id.verify(path, hash)?;
    Ok(id)
}

pub fn confirmed_absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        && path.parent().is_some_and(Path::is_dir)
}

/// The row remains recoverable even after a partial removal. An ambiguous
/// sidecar blocks the entire operation. Never use existence alone as proof.
pub fn trash_one(
    t: &TrashTarget,
    current: &dyn Fn() -> bool,
    remove: &dyn Fn(&Path) -> bool,
) -> Result<(), String> {
    let p = Path::new(&t.path);
    let sc = crate::sidecar::sidecar_path(&t.path);
    let file = verified_identity(p, &t.hash_hex).map_err(|e| e.to_string())?;
    let side = crate::sidecar::verified_copy(&sc, &t.hash_hex)
        .map_err(|e| format!("Sidecar retained. {e}"))?;
    let paired = side
        .map(|(_, data)| {
            let hash = core_raw::hex(&core_raw::content_hash(&data));
            verified_identity(&sc, &hash).map(|id| (id, hash))
        })
        .transpose()
        .map_err(|e| e.to_string())?;
    if !current() || !file.matches(p) {
        return Err("Source or catalog changed".into());
    }
    if !remove(p) || !confirmed_absent(p) {
        return Err("Trash did not confirm removal".into());
    }
    if let Some((id, hash)) = paired {
        if id.verify(&sc, &hash).is_err()
            || !current()
            || !id.matches(&sc)
            || !remove(&sc)
            || !confirmed_absent(&sc)
        {
            return Err("Photo moved to Trash. Restore it before retrying the sidecar.".into());
        }
    }
    Ok(())
}

pub fn trash_checked(
    targets: &[TrashTarget],
    current: &dyn Fn(&TrashTarget) -> bool,
    remove: &dyn Fn(&Path) -> bool,
) -> (Vec<TrashTarget>, Vec<String>) {
    let mut gone = Vec::new();
    let mut errors = Vec::new();
    for t in targets {
        match trash_one(t, &|| current(t), remove) {
            Ok(()) => gone.push(t.clone()),
            Err(e) => errors.push(format!("{} — {e}", t.path)),
        }
    }
    (gone, errors)
}

/// Low-level split operation for callers holding a stable plan.
pub fn trash_files(
    targets: &[TrashTarget],
    remove: &dyn Fn(&Path) -> bool,
) -> (Vec<TrashTarget>, usize) {
    let (gone, errors) = trash_checked(targets, &|_| true, remove);
    (gone, errors.len())
}

/// Brief lock: in one transaction delete each gone target's row ONLY if the row still has the same
/// path and content hash as planned (a row repointed/replaced meanwhile is kept and counted in
/// [`TrashOutcome::changed`]). Returns trashed (rows removed), failed (passed through), hashes of
/// removed rows.
pub fn finalize_trash(
    conn: &Connection,
    gone: &[TrashTarget],
    failed: usize,
) -> Result<TrashOutcome, LibError> {
    let mut out = TrashOutcome {
        failed,
        ..TrashOutcome::default()
    };
    let tx = conn.unchecked_transaction()?;
    {
        let mut del = tx.prepare(
            "DELETE FROM images WHERE id = ?1 AND path = ?2 AND lower(hex(content_hash)) = ?3 AND status='present'" ,
        )?;
        let mut still = tx.prepare("SELECT 1 FROM images WHERE id = ?1")?;
        for t in gone {
            if del.execute(params![t.id, t.path, t.hash_hex])? > 0 {
                out.trashed += 1;
                out.hashes.push(t.hash_hex.clone());
                continue;
            }
            // Zero rows deleted: either the row vanished on its own (not our business) or its
            // path/hash moved under us — only the latter is a repoint we deliberately preserved.
            let kept: Option<i64> = still.query_row(params![t.id], |r| r.get(0)).optional()?;
            if kept.is_some() {
                out.changed += 1;
            }
        }
    }
    tx.commit()?;
    Ok(out)
}

/// Send each image's file (and its `.json` sidecar) to the Trash, then drop the rows of those whose
/// file is gone, in one transaction. Rows already absent are ignored. Dependent rows (edits,
/// keywords, faces, pair links, …) fall away via `ON DELETE CASCADE`.
///
/// A file that fails to trash keeps its catalog row and is counted in `failed`.
pub fn trash_images(conn: &Connection, ids: &[i64]) -> Result<TrashOutcome, LibError> {
    let ctx = make_trash_ctx();
    trash_images_with(conn, ids, &move |p| ctx.delete(p).is_ok())
}

/// `trash_images` with an injectable remover — `remove` returns `true` when the file is gone.
/// Exists so tests can exercise the real file/row path without touching the user's Trash.
pub fn trash_images_with(
    conn: &Connection,
    ids: &[i64],
    remove: &dyn Fn(&Path) -> bool,
) -> Result<TrashOutcome, LibError> {
    let targets = plan_trash(conn, ids)?;
    let (gone, errors) = trash_checked(&targets, &|t| t.current(conn), remove);
    let mut result = finalize_trash(conn, &gone, errors.len())?;
    result.errors = errors;
    Ok(result)
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

//! File-system rules for photo export, shared by the native worker and the legacy Tauri command.
//!
//! Export never overwrites a deliverable and never publishes over a catalog source; both rules
//! live here so the two hosts cannot drift apart.

use chrono::{TimeZone, Utc};
use std::io::Write;
use std::path::Path;

/// Write `bytes` to `dest` atomically: a unique `.darkroom-export-*.part` sibling first, then an
/// atomic rename into place. `replace` picks between replacing an existing `dest` and refusing it.
///
/// A half-written export is indistinguishable from a finished one to the user browsing the folder
/// (a truncated JPEG still decodes to a partial image), so the destination either does not exist
/// or is complete; flushing and syncing must succeed before the rename.
pub fn write_atomic_with_policy(dest: &Path, bytes: &[u8], replace: bool) -> Result<(), String> {
    let part = stage(dest, bytes)?;
    (if replace {
        part.persist(dest)
    } else {
        part.persist_noclobber(dest)
    })
    .map(|_| ())
    .map_err(|e| e.error.to_string())
}

fn stage(dest: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut part = tempfile::Builder::new()
        .prefix(".darkroom-export-")
        .suffix(".part")
        .tempfile_in(parent)
        .map_err(|e| e.to_string())?;
    part.write_all(bytes).map_err(|e| e.to_string())?;
    part.as_file().sync_all().map_err(|e| e.to_string())?;
    Ok(part)
}

/// Sync the output and recheck the actual photo before taking the publication fence.
/// The catalog lock covers only identity lookup and the final atomic name claim.
/// Returns false if cancellation won before that claim.
pub fn publish_verified(
    gate: &crate::publication::PublicationGate,
    token: &crate::publication::PublicationToken,
    database: &crate::catalog::SharedDb,
    dest: &Path,
    bytes: &[u8],
    stopped: impl Fn() -> bool,
) -> Result<bool, String> {
    if stopped() {
        return Ok(false);
    }
    let part = stage(dest, bytes)?;
    let sources = {
        let db = database.lock().map_err(|e| e.to_string())?;
        core_library::index::all_image_paths(&db.conn).map_err(|e| e.to_string())?
    };
    ensure_not_source(dest, &sources)?;
    core_raw::verify_file(Path::new(&token.key.path), &token.key.hash)
        .map_err(|e| format!("Cannot verify {}. {e}", token.key.path))?;
    gate.with_current(token, || {
        let db = database.lock().map_err(|e| e.to_string())?;
        let row =
            core_library::image_by_id(&db.conn, token.image_id.0).map_err(|e| e.to_string())?;
        if !row.is_some_and(|r| r.path == token.key.path && r.content_hash == token.key.hash) {
            return Err(
                "The catalog photo changed during export. Reopen it and try again.".to_string(),
            );
        }
        if stopped() {
            return Ok(false);
        }
        part.persist_noclobber(dest)
            .map_err(|e| format!("Cannot export to {}. {}", dest.display(), e.error))?;
        Ok(true)
    })
    .map_err(|_| "The catalog or photo changed during export.".to_string())?
}

/// Batch photo export has no per-file overwrite confirmation; collisions must preserve both the
/// existing photograph and any concurrent writer's output.
pub fn write_new_export(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_with_policy(dest, bytes, false)
        .map_err(|why| format!("Cannot export to {}. {why}", dest.display()))
}

/// Refuse `dest` when it is, or resolves to, any catalog source path (another image, a symlink
/// alias, a `..` spelling).
pub fn ensure_not_source(dest: &Path, sources: &[String]) -> Result<(), String> {
    // A missing original still owns its catalog path. Resolve its parent so aliases and `..`
    // cannot publish unrelated pixels under a missing row's old content identity.
    let reject = || {
        format!(
            "{} belongs to a catalog photo. Choose another filename or folder.",
            dest.display()
        )
    };
    let parent = |p: &Path| {
        p.parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()
    };
    let name = dest
        .file_name()
        .ok_or_else(|| "Missing export filename".to_owned())?;
    let dir =
        parent(dest).map_err(|e| format!("Cannot open the folder for {}. {e}", dest.display()))?;
    // Existing symlinks may point to a differently named source. For new outputs it
    // suffices to resolve parents of matching basenames, avoiding a stat of every RAW.
    let existing = dest.canonicalize().ok();
    for path in sources {
        let source = Path::new(path);
        if source == dest
            || existing
                .as_ref()
                .is_some_and(|p| source.canonicalize().as_ref().ok() == Some(p))
        {
            return Err(reject());
        }
        let Some(other) = source.file_name() else {
            continue;
        };
        // Reserve case variants even for offline originals on case-insensitive volumes.
        if (other == name
            || other.to_string_lossy().to_lowercase() == name.to_string_lossy().to_lowercase())
            && parent(source).is_ok_and(|p| p == dir)
        {
            return Err(reject());
        }
    }
    Ok(())
}

/// Epoch seconds -> UTC `YYYY-MM-DD` (the `{date}` export token).
pub fn catalog_ymd(epoch_secs: i64) -> String {
    Utc.timestamp_opt(epoch_secs, 0).single().map_or_else(
        || "unknown".to_owned(),
        |t| t.format("%Y-%m-%d").to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_no_part_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("photo.jpg");
        write_new_export(&dest, b"finished").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"finished");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn noclobber_refuses_an_existing_file_and_cleans_its_temp() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("photo.jpg");
        std::fs::write(&dest, b"previous export").unwrap();
        assert!(write_new_export(&dest, b"new pixels").is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"previous export");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn replace_policy_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("photo.jpg");
        std::fs::write(&dest, b"old").unwrap();
        write_atomic_with_policy(&dest, b"new", true).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
    }

    #[test]
    fn a_failed_write_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("missing-subdir").join("photo.jpg");
        assert!(write_new_export(&dest, b"x").is_err());
        assert!(!dest.exists());
    }

    #[test]
    fn protects_sources_through_dot_aliases_and_allows_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.png");
        std::fs::write(&source, b"original").unwrap();
        let sources = vec![source.to_string_lossy().into_owned()];
        assert!(ensure_not_source(&source, &sources).is_err());
        assert!(ensure_not_source(&dir.path().join("./original.png"), &sources).is_err());
        let up = dir.path().join("sub/../original.png");
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        assert!(ensure_not_source(&up, &sources).is_err());
        assert!(ensure_not_source(&dir.path().join("export.png"), &sources).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn protects_symlink_aliases_and_missing_sources_through_parent_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.png");
        let alias = dir.path().join("alias.png");
        std::fs::write(&source, b"original").unwrap();
        std::os::unix::fs::symlink(&source, &alias).unwrap();
        assert!(ensure_not_source(&alias, &[source.to_string_lossy().into_owned()]).is_err());

        let original_dir = dir.path().join("originals");
        let alias_dir = dir.path().join("aliasdir");
        std::fs::create_dir(&original_dir).unwrap();
        std::os::unix::fs::symlink(&original_dir, &alias_dir).unwrap();
        let missing = [original_dir
            .join("missing.dng")
            .to_string_lossy()
            .into_owned()];
        assert!(ensure_not_source(&alias_dir.join("missing.dng"), &missing).is_err());
    }

    #[test]
    fn missing_original_reserves_case_variants_but_not_other_directories() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let sources = vec![dir.path().join("IMG.JPG").to_string_lossy().into_owned()];
        assert!(ensure_not_source(&dir.path().join("img.jpg"), &sources).is_err());
        assert!(ensure_not_source(&other.path().join("img.jpg"), &sources).is_ok());
    }

    #[test]
    fn competing_exports_publish_exactly_one_complete_file_and_preserve_unowned_parts() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("photo.jpg");
        let sentinel = dir.path().join("photo.jpg.part");
        std::fs::write(&sentinel, b"unrelated").unwrap();
        let start = std::sync::Barrier::new(2);
        let write = |bytes: &[u8]| {
            start.wait();
            write_new_export(&dest, bytes)
        };
        let (a, b) = std::thread::scope(|scope| {
            let one = scope.spawn(|| write(b"one"));
            let two = scope.spawn(|| write(b"two"));
            (one.join().unwrap(), two.join().unwrap())
        });
        assert_ne!(a.is_ok(), b.is_ok());
        let (winner, loser) = if a.is_ok() { (b"one", b) } else { (b"two", a) };
        assert_eq!(std::fs::read(&dest).unwrap(), winner);
        assert!(loser.unwrap_err().contains("photo.jpg"));
        assert_eq!(std::fs::read(sentinel).unwrap(), b"unrelated");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn jpeg_and_png_originals_and_paired_jpegs_survive_export() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["source.jpg", "source.png", "IMG_1234.jpg"] {
            let dest = dir.path().join(name);
            let image = image::RgbImage::from_pixel(8, 8, image::Rgb([124u8, 7, 42]));
            image.save(&dest).unwrap();
            let original = std::fs::read(&dest).unwrap();
            let sources = vec![
                dir.path()
                    .join("IMG_1234.CR3")
                    .to_string_lossy()
                    .into_owned(),
                dest.to_string_lossy().into_owned(),
            ];
            assert!(ensure_not_source(&dest, &sources).is_err());
            // Even bypassing the precheck cannot overwrite an existing entry.
            assert!(write_new_export(&dest, b"render").is_err());
            assert_eq!(std::fs::read(&dest).unwrap(), original);
        }
    }

    #[test]
    fn catalog_ymd_formats_a_day() {
        assert_eq!(catalog_ymd(1_704_067_200), "2024-01-01");
        let day = catalog_ymd(1_780_000_000);
        assert_eq!(day.len(), 10);
        assert_eq!(&day[4..5], "-");
    }
}

#[cfg(test)]
mod verified_tests {
    use super::*;
    use crate::publication::{PublicationGate, SourceKey};
    use core_model::identity::ImageId;
    use std::sync::{Arc, Mutex};

    #[test]
    fn cancellation_and_stale_identity_discard_synced_exports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.png");
        let out = dir.path().join("out.png");
        std::fs::write(&path, b"red").unwrap();
        let digest = core_raw::content_hash(b"red");
        let db = core_db::Db::open_in_memory().unwrap();
        db.conn.execute("INSERT INTO images(content_hash,file_size,path,original_filename,status,imported_at) VALUES(?1,3,?2,'original.png','present',0)",core_db::rusqlite::params![&digest[..],path.to_str().unwrap()]).unwrap();
        let image = ImageId(db.conn.last_insert_rowid());
        let database = Arc::new(Mutex::new(db));
        let gate = PublicationGate::default();
        let token = gate
            .capture(
                image,
                SourceKey {
                    hash: core_raw::hex(&digest),
                    path: path.display().to_string(),
                },
            )
            .unwrap();
        let publish = |stop: &dyn Fn() -> bool| {
            publish_verified(&gate, &token, &database, &out, b"render", stop)
        };
        let calls = std::cell::Cell::new(0);
        assert!(!publish(&|| {
            calls.set(calls.get() + 1);
            calls.get() == 2
        })
        .unwrap());
        assert_eq!(calls.get(), 2);
        std::fs::write(&path, b"green").unwrap();
        assert!(publish(&|| false)
            .unwrap_err()
            .contains("no longer matches"));
        std::fs::write(&path, b"red").unwrap();
        database
            .lock()
            .unwrap()
            .conn
            .execute("UPDATE images SET path='relinked.png'", [])
            .unwrap();
        assert!(publish(&|| false).unwrap_err().contains("photo changed"));
        database
            .lock()
            .unwrap()
            .conn
            .execute("UPDATE images SET path=?1", [path.to_str().unwrap()])
            .unwrap();
        gate.invalidate_all();
        assert!(publish(&|| false)
            .unwrap_err()
            .contains("catalog or photo changed"));
        assert!(!out.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

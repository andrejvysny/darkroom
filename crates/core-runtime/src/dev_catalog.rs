//! Preflight for opt-in fixture runs. Complete this before settings, migration,
//! watcher, or sidecar services start. Explicit user catalogs bypass fixture mode.
use core_db::rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub enum Host {
    Native,
    Legacy,
}

fn reject(path: &Path) -> io::Error {
    io::Error::other(format!(
        "Unsafe fixture path {}. Use a fresh fixture root and copy media into its media directory.",
        path.display()
    ))
}

fn check_entry(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.is_symlink() || !(meta.is_dir() || meta.is_file()) {
        return Err(reject(path));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.is_file() && meta.nlink() != 1 {
            return Err(reject(path));
        }
    }
    Ok(())
}

fn check_tree(dir: &Path) -> io::Result<()> {
    for entry in dir.read_dir()? {
        let path = entry?.path();
        check_entry(&path)?;
        if path.is_dir() {
            check_tree(&path)?;
        }
    }
    Ok(())
}

fn check_path(path: &Path, root: &Path) -> io::Result<()> {
    // Check both the spelling and the target. An absent original still owns
    // its sidecar path, so canonicalizing just the files that exist is unsafe.
    if !path.starts_with(root)
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(reject(path));
    }
    Ok(())
}

fn check_catalog(path: &Path, media: &Path) -> io::Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(io::Error::other)?;
    for table in ["images", "folders", "sidecar_outbox", "decode_failure"] {
        let exists = db
            .query_row(
                "SELECT 1 FROM sqlite_schema WHERE name=?1 AND type='table'",
                [table],
                |_| Ok(()),
            )
            .optional()
            .map_err(io::Error::other)?;
        if exists.is_none() {
            continue;
        }
        let mut stmt = db
            .prepare(&format!("SELECT path FROM {table}"))
            .map_err(io::Error::other)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(io::Error::other)?;
        for row in rows {
            check_path(Path::new(&row.map_err(io::Error::other)?), media)?;
        }
    }
    Ok(())
}

/// Returns the host's data directory. Each host gets separate settings, backups,
/// caches and copies of the tiny committed PNG. Tests can pass a disposable workspace.
pub fn prepare(workspace: &Path, host: Host) -> io::Result<PathBuf> {
    let mut root = workspace.canonicalize()?;
    let name = match host {
        Host::Native => "native",
        Host::Legacy => "legacy",
    };
    for part in ["target", "darkroom-dev", name] {
        root.push(part);
        match std::fs::create_dir(&root) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => check_entry(&root)?,
        }
        if !root.is_dir() {
            return Err(reject(&root));
        }
    }
    check_tree(&root)?;
    let media = root.join("media");
    let catalog = root.join("catalog.db");
    check_catalog(&catalog, &media)?;
    let config = root.join("logging.json");
    if config.try_exists()? {
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(config)?).map_err(io::Error::other)?;
        if let Some(dir) = settings.get("directory").and_then(|v| v.as_str()) {
            check_path(Path::new(dir), &root)?;
        }
    }
    let _probe = tempfile::NamedTempFile::new_in(&root)?;
    std::fs::create_dir_all(&media)?;
    let sample = media.join("fixture.png");
    if !sample.try_exists()? {
        use std::io::Write;
        let mut staged = tempfile::NamedTempFile::new_in(&media)?;
        staged.write_all(include_bytes!("../../../src-tauri/icons/128x128.png"))?;
        staged.persist_noclobber(&sample).map_err(|e| e.error)?;
    }
    eprintln!(
        "Darkroom fixture catalog {}\nFixture media {}",
        catalog.display(),
        media.display()
    );
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hosts_have_independent_media_and_a_copied_catalog_cannot_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let native = prepare(tmp.path(), Host::Native).unwrap();
        let legacy = prepare(tmp.path(), Host::Legacy).unwrap();
        assert_ne!(native, legacy);
        let fixture = legacy.join("media/fixture.png");
        let sidecar = fixture.with_extension("png.json");
        std::fs::write(&sidecar, b"sentinel").unwrap();
        let bytes = std::fs::read(&fixture).unwrap();
        let path = native.join("catalog.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE images(path TEXT); PRAGMA user_version=25")
            .unwrap();
        db.execute("INSERT INTO images VALUES(?1)", [fixture.to_str().unwrap()])
            .unwrap();
        drop(db);
        let original = std::fs::read(&path).unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        assert!(prepare(tmp.path(), Host::Native).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
        assert_eq!(std::fs::read(&fixture).unwrap(), bytes);
        assert_eq!(std::fs::read(sidecar).unwrap(), b"sentinel");
        assert!(!native.join("catalog.db.writer.lock").exists());
    }
    #[cfg(unix)]
    #[test]
    fn refuses_links_to_external_files_and_traversal_before_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = prepare(tmp.path(), Host::Native).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, b"outside").unwrap();
        let alias = root.join("media/fixture.png.json");
        std::os::unix::fs::symlink(&outside, &alias).unwrap();
        assert!(prepare(tmp.path(), Host::Native).is_err());
        std::fs::remove_file(&alias).unwrap();
        std::fs::hard_link(&outside, &alias).unwrap();
        assert!(prepare(tmp.path(), Host::Native).is_err());
        assert_eq!(std::fs::read(outside).unwrap(), b"outside");
        assert!(check_path(&root.join("media/../catalog.db"), &root.join("media")).is_err());
    }
}

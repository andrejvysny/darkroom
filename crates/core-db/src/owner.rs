//! Lifetime ownership for cooperating Darkroom writers on local filesystems.
//! Older builds and tools opening SQLite directly do not take this advisory lock.
//! Do not depend on it on volumes that emulate or ignore OS file locks.
use crate::DbError;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

/// Lock a stable sibling before SQLite opens the file or creates a WAL. Never unlink
/// it on shutdown. Doing so could let two waiters lock different inodes. The OS
/// releases the handle even if the owner crashes.
pub(super) fn acquire(path: &Path) -> Result<(PathBuf, File), DbError> {
    let canonical = match path.symlink_metadata() {
        Ok(_) => path.canonicalize()?, // Includes aliases. Dangling symlinks fail closed.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let name = path
                .file_name()
                .ok_or_else(|| std::io::Error::other("Missing catalog filename"))?;
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .canonicalize()?
                .join(name)
        }
        Err(err) => return Err(err.into()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SQLite's WAL and the owner file are both path-based.
        if canonical.metadata().is_ok_and(|m| m.nlink() > 1) {
            return Err(std::io::Error::other(
                "Cannot safely open a hard-linked catalog. Use a separate copy.",
            )
            .into());
        }
    }
    let mut name = canonical.as_os_str().to_os_string();
    name.push(".writer.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(name)?;
    match file.try_lock() {
        Ok(()) => Ok((canonical, file)),
        Err(TryLockError::WouldBlock) => Err(DbError::InUse(canonical)),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

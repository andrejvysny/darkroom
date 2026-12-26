//! Source removal is the final, non-replayable part of an import. A crash
//! before this point leaves a verified destination that can be adopted. A
//! restart never turns a prior session's copy into permission to delete.
use super::{CommitCtx, ImportStats};
use core_library::trash::{confirmed_absent, verified_identity, TrashTarget};
use std::io;
use std::path::{Path, PathBuf};

/// Avoid keeping one descriptor per card entry open for the whole session.
#[derive(PartialEq, Eq)]
pub(super) struct Stamp {
    modified: std::time::SystemTime,
    #[cfg(unix)]
    unix: (u64, u64, i64, i64),
}

impl Stamp {
    pub fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            unix: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// Sync the published names *and* the directory chain, including newly
/// created year/day directories. Unknown storage cannot authorize removal.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn sync_storage(path: &Path) -> io::Result<()> {
    use std::{fs::File, os::fd::AsRawFd};
    let path = path.canonicalize()?;
    let file = File::open(&path)?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fd stays open for this call and a successful fstatfs fills stat.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: checked success above.
    let stat = unsafe { stat.assume_init() };
    #[cfg(target_os = "linux")]
    let supported = matches!(stat.f_type as u64, 0xef53 | 0x58465342 | 0x9123683e); // ext, XFS, btrfs
    #[cfg(target_os = "macos")]
    let supported = (stat.f_flags & libc::MNT_LOCAL as u32) != 0
        && stat.f_fstypename[..5]
            .iter()
            .map(|c| *c as u8)
            .eq(*b"apfs\0");
    if !supported {
        return Err(io::Error::other("Unverified storage type"));
    }
    file.sync_all()?;
    for parent in path.ancestors().skip(1) {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: this fcntl command takes an open fd and no extra argument.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn sync_storage(_: &Path) -> io::Result<()> {
    Err(io::Error::other(
        "Directory durability is unverified on this platform",
    ))
}

pub(super) struct Pending {
    pub source: PathBuf,
    pub original: Option<Stamp>,
    pub dest: TrashTarget,
    pub sidecar_hash: Option<String>,
    pub adopted: bool,
}

impl Pending {
    /// Any uncertain outcome ends this operation. Retrying an import can
    /// repair missing catalog state but never repeats a Trash request.
    fn finish(&self, ctx: &CommitCtx<'_>) -> Result<(), String> {
        if self.adopted {
            return Err("Recovered a previous copy".into());
        }
        let control = ctx.control;
        if control.should_stop() {
            return Err("Import stopped".into());
        }
        let path = Path::new(&self.dest.path);
        let hash = &self.dest.hash_hex;
        let dest = verified_identity(path, hash).map_err(|e| e.to_string())?;
        control.sync_move_storage(path).map_err(|e| e.to_string())?;
        let source_sc = core_library::sidecar::sidecar_path(&self.source.to_string_lossy());
        let target_sc = core_library::sidecar::sidecar_path(&self.dest.path);
        let paired = if let Some(sc_hash) = &self.sidecar_hash {
            let from = verified_identity(&source_sc, sc_hash).map_err(|e| e.to_string())?;
            let to = verified_identity(&target_sc, sc_hash).map_err(|e| e.to_string())?;
            control
                .sync_move_storage(&target_sc)
                .map_err(|e| e.to_string())?;
            Some((from, to))
        } else {
            if !confirmed_absent(&source_sc) {
                return Err("Source sidecar changed".into());
            }
            None
        };
        let src = verified_identity(&self.source, hash).map_err(|e| e.to_string())?;
        let current = || {
            let mut ok = false;
            !control.should_stop()
                && control.commit(&mut |_| {
                    ok = ctx.db.lock().is_ok_and(|db| self.dest.current(&db.conn));
                })
                && ok
                && dest.matches(path)
        };
        if !current()
            || !src.matches(&self.source)
            || self.original.is_none()
            || self.original != Stamp::read(&self.source)
            || dest.matches(&self.source)
            || paired
                .as_ref()
                .is_some_and(|(from, to)| !from.matches(&source_sc) || !to.matches(&target_sc))
        {
            return Err("Source, destination or catalog changed".into());
        }
        if !control.trash_source(&self.source) || !confirmed_absent(&self.source) {
            return Err(
                "Could not confirm Trash. Inspect the source and Trash before retrying.".into(),
            );
        }
        if let Some((from, to)) = paired {
            if !current()
                || !from.matches(&source_sc)
                || !to.matches(&target_sc)
                || !control.trash_source(&source_sc)
                || !confirmed_absent(&source_sc)
            {
                return Err("Photo moved to Trash. Check the original sidecar.".into());
            }
        }
        Ok(())
    }
}

pub(super) fn complete(
    ctx: &CommitCtx<'_>,
    stats: &mut ImportStats,
    moves: Vec<Pending>,
    catalog: Option<PathBuf>,
    pairs_complete: bool,
) {
    if moves.is_empty() {
        return;
    }
    let durable = catalog
        .ok_or_else(|| "No durable catalog commit".to_string())
        .and_then(|path| {
            ctx.control
                .sync_move_storage(&path)
                .map_err(|e| e.to_string())
        });
    for candidate in moves {
        let outcome = if !pairs_complete {
            Err("Pairing incomplete".into())
        } else if stats.interrupted {
            Err("Import interrupted".into())
        } else {
            durable.clone().and_then(|()| candidate.finish(ctx))
        };
        if let Err(reason) = outcome {
            if !confirmed_absent(&candidate.source) {
                stats.source_retained += 1;
            }
            stats
                .failures
                .push(format!("{} — copied. {reason}", candidate.source.display()));
        }
    }
}

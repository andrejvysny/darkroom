//! core-import — ingest RAW files from a source (e.g. an SD card) into the library.
//!
//! Modes: copy+add, move+add (verified before source deletion), reference (add-in-place).
//! Copy/move route into `‹library_root›/YYYY/YYYY-MM-DD/` by EXIF capture date, verify the
//! destination by content hash, handle filename collisions, and skip already-catalogued files.
//!
//! The DB mutex is held only for brief catalog writes — the slow per-file copy/hash/thumbnail work
//! runs UNLOCKED so concurrent IPC (library queries, etc.) stays responsive during a long import.

pub mod error;
mod move_source;
pub mod pair;

pub use error::ImportError;
pub use pair::{detect_pairs, pair_roles, PairGroup, Pairing};

use chrono::DateTime;
use core_db::rusqlite::{params, Connection};
use core_db::Db;
use core_library::{
    image_by_id, insert_image, now_epoch, process_bytes, relink_missing_image, FailureFacts,
    ImageRow, ProcessedImage, ThumbCache, THUMB_SIZE,
};
use core_raw::{content_hash, hash_file};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    Copy,
    Move,
    Reference,
}

impl ImportMode {
    fn as_str(self) -> &'static str {
        match self {
            ImportMode::Copy => "copy",
            ImportMode::Move => "move",
            ImportMode::Reference => "reference",
        }
    }
}

/// Identity changes made by one catalog commit, reported while the host's fence is held.
pub trait SourceEvents {
    /// An image row now describes these bytes at this path (relink of a missing row, or a fresh
    /// insert). A fresh insert may REUSE a rowid retired by an earlier delete (`images.id` has no
    /// AUTOINCREMENT), so the host must register the identity before anything publishes against it.
    fn source_changed(&mut self, image_id: i64, content_hash_hex: &str, path: &str);
}

/// A [`SourceEvents`] sink that drops everything — the default for hosts without an identity index.
pub struct NoSourceEvents;
impl SourceEvents for NoSourceEvents {
    fn source_changed(&mut self, _image_id: i64, _content_hash_hex: &str, _path: &str) {}
}

/// Host control is checked between import chunks and before every source removal.
pub trait ImportControl: Sync {
    /// True when the host wants the run to stop before the next chunk.
    fn should_stop(&self) -> bool;
    /// Called once, right after the first catalog row of this run is committed.
    fn committed(&self) {}
    /// The published file and its parent directories must be stable before source removal.
    fn sync_move_storage(&self, path: &Path) -> std::io::Result<()> {
        move_source::sync_storage(path)
    }
    /// Called only for a freshly published and durably committed Move.
    fn trash_source(&self, path: &Path) -> bool {
        core_library::trash::make_trash_ctx().delete(path).is_ok()
    }
    /// Run one catalog commit inside the host's publication fence. Return false (without
    /// calling `commit`) when the catalog this run started on is no longer current.
    fn commit(&self, commit: &mut dyn FnMut(&mut dyn SourceEvents)) -> bool {
        commit(&mut NoSourceEvents);
        true
    }
}

/// Never stops; for callers without a host (CLI, benches, tests).
pub struct RunToEnd;
impl ImportControl for RunToEnd {
    fn should_stop(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportStats {
    pub session_id: i64,
    pub total: usize,
    pub added: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Per-photo failures, retained so a retry can identify its input.
    pub failures: Vec<String>,
    /// Move-mode files that were catalogued but whose original could NOT be sent to Trash
    /// (the library copy is intact; the source was left in place). Distinct from `failed`.
    pub source_retained: usize,
    /// Camera companions (JPEG/HEIF) linked to their RAW — only non-zero under [`Pairing::Pair`].
    pub paired: usize,
    /// Files this build can never decode (unknown body, unsupported compression). A strict subset
    /// of `failed`; each is recorded in `decode_failure` and, crucially, never copied into the
    /// library — an unreadable body leaves nothing behind.
    pub unsupported: usize,
    /// The run stopped early at the host's request. Everything counted in
    /// `added`/`skipped`/`failed` is committed and valid.
    pub interrupted: bool,
    /// Selected files never reached because the run stopped.
    pub not_processed: usize,
}

/// Content-hash dedup classification of a source file. `Pending` is the listing default; the real
/// status is resolved by [`dedup_scan`] (BLAKE3 of the file vs the catalog + the rest of the batch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceStatus {
    /// Not yet hash-checked (just listed).
    Pending,
    /// Content hash absent from the catalog and unique in this batch.
    New,
    /// Content hash already `present` in the catalog (exact byte match).
    DuplicateLibrary,
    /// Identical content already appeared earlier in this same batch.
    DuplicateBatch,
}

/// One source file as listed by [`list_source`], from filesystem metadata ONLY (no file read, hash,
/// or decode — so listing a full card is instant). Status starts `Pending`; dedup runs in the
/// background. The thumbnail is loaded lazily, per file, on demand (`import_thumb`), never up front.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceFile {
    /// Absolute source path (the commit selection key).
    pub path: String,
    pub filename: String,
    pub size_bytes: i64,
    /// File modification time (epoch seconds) — a fast stand-in for capture date in the list. The
    /// real EXIF capture date is read at commit time for on-disk date routing.
    pub mtime: i64,
    pub status: SourceStatus,
    /// Source format bucket ("raw" | "jpeg" | "png") — drives the Import dialog's by-type filter.
    pub kind: String,
    /// Identity of the RAW+JPEG/HEIF group this file belongs to (`None` when unpaired). Members of
    /// one group share the key, so the dialog can select/deselect a pair as a unit.
    pub pair_key: Option<String>,
    /// `"primary"` (the RAW) or `"secondary"` (its camera companion); `None` when unpaired.
    pub pair_role: Option<String>,
}

/// A resolved dedup verdict for one path (the output of [`dedup_scan`]).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupResult {
    pub path: String,
    pub status: SourceStatus,
}

/// `YYYY/YYYY-MM-DD` from an epoch-seconds capture date (naive-as-UTC, matching how it was stored).
/// Public: also used by the `hdr_merge` command to route a generated merged-HDR EXR.
pub fn date_subpath(epoch: i64) -> String {
    DateTime::from_timestamp(epoch, 0)
        .map(|dt| dt.format("%Y/%Y-%m-%d").to_string())
        .unwrap_or_else(|| "unknown/unknown".to_string())
}

fn file_mtime_epoch(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Pick a non-colliding destination path within `dir` for `filename` (suffixes `_1`, `_2`, …).
/// Public: also used by the `hdr_merge` command for generated merged-HDR EXRs.
pub fn unique_dest(dir: &Path, filename: &str) -> PathBuf {
    let primary = dir.join(filename);
    if !primary.exists() {
        return primary;
    }
    let path = Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    for n in 1.. {
        let name = if ext.is_empty() {
            format!("{stem}_{n}")
        } else {
            format!("{stem}_{n}.{ext}")
        };
        let cand = dir.join(name);
        if !cand.exists() {
            return cand;
        }
    }
    unreachable!()
}

fn create_session(conn: &Connection, source: &str, mode: ImportMode) -> Result<i64, ImportError> {
    conn.execute(
        "INSERT INTO import_sessions(source_volume, mode, started_at) VALUES(?1, ?2, ?3)",
        params![source, mode.as_str(), now_epoch()],
    )?;
    Ok(conn.last_insert_rowid())
}

fn finish_session(conn: &Connection, stats: &ImportStats) -> Result<(), ImportError> {
    conn.execute(
        "UPDATE import_sessions SET finished_at=?1, file_count=?2, skipped_count=?3 WHERE id=?4",
        params![
            now_epoch(),
            stats.added as i64,
            stats.skipped as i64,
            stats.session_id
        ],
    )?;
    Ok(())
}

/// Content hashes of `present` rows, preloaded to skip already-catalogued files. Only `present`
/// rows pre-skip: a `missing` row (its original was deleted) must NOT short-circuit a re-import —
/// `relink_missing_image` relinks that row to the freshly-imported copy instead.
fn preload_present_hashes(conn: &Connection) -> Result<HashSet<[u8; 32]>, ImportError> {
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    let mut stmt = conn.prepare("SELECT content_hash FROM images WHERE status = 'present'")?;
    let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
    for h in rows.flatten() {
        if h.len() == 32 {
            let mut a = [0u8; 32];
            a.copy_from_slice(&h);
            seen.insert(a);
        }
    }
    Ok(seen)
}

/// Private stages live beside the destination. Dropping a pending item removes
/// only its uncommitted stages, including on duplicate, shutdown and stale runs.
#[derive(Default)]
struct Publication {
    photo: Option<tempfile::NamedTempFile>,
    sidecar: Option<tempfile::NamedTempFile>,
    metadata: Option<core_library::Sidecar>,
    adopted: bool,
    published: bool,
    original: Option<move_source::Stamp>,
    sidecar_hash: Option<String>,
}

fn stage_bytes(
    dir: &Path,
    bytes: &[u8],
    expected: &[u8; 32],
) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let mut file = tempfile::Builder::new()
        .prefix(".darkroom-import-")
        .suffix(".part")
        .tempfile_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    core_raw::verify_file(file.path(), &core_raw::hex(expected))?;
    Ok(file)
}

impl Publication {
    fn publish(&mut self, path: &str) -> std::io::Result<()> {
        if let Some(photo) = self.photo.take() {
            photo.persist_noclobber(path).map_err(|e| e.error)?;
            self.published = true;
        }
        if let Some(sidecar) = self.sidecar.take() {
            sidecar
                .persist_noclobber(core_library::sidecar::sidecar_path(path))
                .map_err(|e| e.error)?;
        }
        Ok(())
    }
}

/// Outcome of the unlocked per-file processing phase, consumed by the (briefly-locked) catalog step.
enum Outcome {
    /// Content already `present` in the catalog (pre-copy hash match) — nothing was copied. Carries
    /// the hash so pairing can still resolve this path to its existing catalog row.
    Skip([u8; 32]),
    /// Copied (or referenced) + processed; ready to catalog. `src_to_trash` is `Some` (Move mode,
    /// after a hash-verified copy) and is trashed by the caller *only after* the row is committed.
    /// `processed` is boxed — it dwarfs the other variants, so inline it would bloat every `Outcome`.
    Ready {
        processed: Box<ProcessedImage>,
        publication: Box<Publication>,
        src_hash: [u8; 32],
        src_to_trash: Option<PathBuf>,
    },
    /// This build can never decode the file — determined by the pre-copy metadata read, so NOTHING
    /// was copied. Recorded against the source path; the source is left exactly where it is (a Move
    /// import never trashes an original we could not read).
    Unsupported(core_raw::RawError),
}

/// Run an import. `progress(done, total, added)` fires per file; `added` is the freshly-inserted
/// row when that file was added to the catalog (`None` for skips/failures), letting callers stream
/// new images to the UI live. When `recursive` is false only the top-level of `source` is scanned;
/// when true the whole subtree is walked.
///
/// `db` is locked only briefly — once up front (folder row + present-hash snapshot + session), once
/// per catalogued file (relink/insert + session stamp + row read-back), and once at the end (session
/// finish). The copy/hash/thumbnail work between locks runs unlocked.
#[allow(clippy::too_many_arguments)]
pub fn import<F>(
    db: &Mutex<Db>,
    thumbs: &ThumbCache,
    source: &Path,
    mode: ImportMode,
    library_root: &Path,
    recursive: bool,
    pairing: Pairing,
    progress: F,
    control: &dyn ImportControl,
) -> Result<ImportStats, ImportError>
where
    F: Fn(usize, usize, Option<&ImageRow>),
{
    let files = core_library::enumerate_raws(source, recursive);
    import_files(
        db,
        thumbs,
        source,
        &files,
        mode,
        library_root,
        pairing,
        None,
        progress,
        control,
    )
}

/// Number of source files handled by one parallel batch. Small enough that the catalog step (and
/// with it `seen`, the running duplicate set) advances often — a whole chunk is processed before any
/// of its hashes are known to the rest of the run — and large enough to keep the pool busy.
const CHUNK: usize = 16;

/// Worker count for the unlocked per-file phase. Reference mode is pure CPU (decode + thumbnail), so
/// it takes every core. Copy/Move additionally streams the file through the destination volume;
/// past ~4 concurrent writers a card reader or spinning disk slows down instead of speeding up, and
/// the extra threads only inflate peak memory (each holds a whole RAW in a buffer).
///
/// `DARKROOM_IMPORT_WORKERS`, when set to a positive integer, overrides the computed value outright
/// (any mode). Unset, non-numeric, or zero falls through to the default below. This is a pure
/// override — `bench_import` uses it to force a worker count per benchmark run; a future
/// user-facing setting is expected to reuse the same knob.
fn worker_count(mode: ImportMode) -> usize {
    if let Some(n) = std::env::var("DARKROOM_IMPORT_WORKERS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        return n;
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    match mode {
        ImportMode::Reference => cores,
        ImportMode::Copy | ImportMode::Move => cores.min(4),
    }
}

/// Metadata to apply to every freshly-imported row (Lightroom "Apply During Import"). All optional.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportOptions {
    /// Star rating 0–5 to stamp on imported images.
    pub rating: Option<i64>,
    /// Flag ("pick" | "reject"); "none"/absent leaves it unset.
    pub flag: Option<String>,
    /// Keyword names to attach (created on demand).
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Existing collection to add the batch to.
    pub collection_id: Option<i64>,
    /// New collection name (created when `collection_id` is absent).
    pub new_collection: Option<String>,
}

impl ImportOptions {
    /// Called within the image transaction. Cache a newly created collection only after commit.
    fn apply(
        &self,
        conn: &Connection,
        id: i64,
        current: Option<i64>,
    ) -> Result<Option<i64>, ImportError> {
        let mut mirror = false;
        if let Some(stars) = self.rating {
            if !(0..=5).contains(&stars) {
                return Err(ImportError::Sidecar("Invalid star rating".into()));
            }
            core_library::set_rating(conn, id, stars)?;
            mirror = true;
        }
        match self.flag.as_deref() {
            Some(flag @ ("pick" | "reject")) => {
                core_library::set_flag(conn, id, flag)?;
                mirror = true;
            }
            Some("none" | "") | None => {}
            _ => return Err(ImportError::Sidecar("Invalid import flag".into())),
        }
        for word in self
            .keywords
            .iter()
            .map(|k| k.trim())
            .filter(|k| !k.is_empty())
        {
            core_library::keywords::add_keyword_to_image(conn, id, word)?;
            mirror = true;
        }
        let collection = match (
            current.or(self.collection_id),
            self.new_collection.as_deref(),
        ) {
            (Some(cid), _) => Some(cid),
            (None, Some(name)) if !name.trim().is_empty() => {
                Some(core_library::create_collection(conn, name, false, None)?)
            }
            _ => None,
        };
        if let Some(cid) = collection {
            core_library::add_images_to_collection(conn, cid, &[id])?;
        }
        if mirror {
            core_library::outbox::queue_metadata(conn, id)?;
        }
        Ok(collection)
    }
}

/// Run-constant inputs of the catalog step, so the per-file helpers stay short.
struct CommitCtx<'a> {
    db: &'a Mutex<Db>,
    control: &'a dyn ImportControl,
    folder_id: i64,
    session_id: i64,
    imported_at: i64,
    pairing_on: bool,
    options: &'a ImportOptions,
    collection: std::cell::Cell<Option<i64>>,
}

/// Mutable state threaded through the catalog step, in file order.
#[derive(Default)]
struct RunState {
    moves: Vec<move_source::Pending>,
    stats: ImportStats,
    /// Content hashes already accounted for. Grows here and ONLY here: the parallel phase reads a
    /// snapshot, so two identical files inside one chunk both get processed and the second is
    /// caught by the catalog step.
    seen: HashSet<[u8; 32]>,
    /// Source path → catalog row for rows added this run, for the pairing pass.
    new_ids: HashMap<PathBuf, i64>,
    /// Source path → content hash for files that were NOT added (already catalogued, or a duplicate
    /// of an earlier file in this run) — so a companion JPEG still pairs with a RAW that was
    /// skipped, or that arrived in an earlier import.
    src_hashes: HashMap<PathBuf, [u8; 32]>,
}

/// Import an explicit list of source files — the staged-preview commit path. Shares every per-file
/// catalog rule with [`import`] (which is just the "enumerate the whole source" wrapper). `source`
/// labels the import session and, in Reference mode, becomes the watched root.
///
/// Files are handled a [`CHUNK`] at a time: the unlocked read/copy/verify/decode/thumbnail work runs
/// in parallel across the chunk, then the catalog step replays the chunk's outcomes **in input
/// order** under brief locks — so row order, progress order, and every dedup rule are exactly what
/// the old file-at-a-time loop produced.
///
/// `control` is polled between chunks and before removals (see [`ImportControl`]); an interrupted run still runs
/// the pairing pass and finishes the session row over what was actually committed. Every catalog
/// write after the unlocked phase runs inside [`ImportControl::commit`]; when the fence reports the
/// catalog gone, the run stops as if interrupted — earlier commits stay valid, `Ok(stats)` is
/// returned, and the pairing pass is skipped.
#[allow(clippy::too_many_arguments)]
pub fn import_files<F>(
    db: &Mutex<Db>,
    thumbs: &ThumbCache,
    source: &Path,
    files: &[PathBuf],
    mode: ImportMode,
    library_root: &Path,
    pairing: Pairing,
    preview_edge: Option<u32>,
    progress: F,
    control: &dyn ImportControl,
) -> Result<ImportStats, ImportError>
where
    F: Fn(usize, usize, Option<&ImageRow>),
{
    import_files_with_options(
        db,
        thumbs,
        source,
        files,
        mode,
        library_root,
        pairing,
        preview_edge,
        &ImportOptions::default(),
        progress,
        control,
    )
}

/// Import with marks committed atomically per photo, including its mirror intent.
#[allow(clippy::too_many_arguments)]
pub fn import_files_with_options<F>(
    db: &Mutex<Db>,
    thumbs: &ThumbCache,
    source: &Path,
    files: &[PathBuf],
    mode: ImportMode,
    library_root: &Path,
    pairing: Pairing,
    preview_edge: Option<u32>,
    options: &ImportOptions,
    progress: F,
    control: &dyn ImportControl,
) -> Result<ImportStats, ImportError>
where
    F: Fn(usize, usize, Option<&ImageRow>),
{
    let total = files.len();
    // Built before anything is written to the catalog: a pool that cannot be created must not leave
    // a half-open import session behind.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count(mode))
        .build()
        .map_err(|e| ImportError::Io(std::io::Error::other(e.to_string())))?;

    // Brief lock: destination folder row (copy/move = library root; reference = the source),
    // present-hash snapshot, and the session row.
    let (folder_id, seen, session_id) = {
        let guard = db.lock().expect("import: db mutex poisoned");
        let conn = &guard.conn;
        let folder_id = match mode {
            ImportMode::Reference => core_library::add_root(conn, source)?,
            _ => core_library::add_root(conn, library_root)?,
        };
        let seen = preload_present_hashes(conn)?;
        let session_id = create_session(conn, &source.display().to_string(), mode)?;
        (folder_id, seen, session_id)
    };

    let ctx = CommitCtx {
        db,
        control,
        folder_id,
        session_id,
        imported_at: now_epoch(),
        pairing_on: pairing == Pairing::Pair,
        options,
        collection: Default::default(),
    };
    let mut st = RunState {
        stats: ImportStats {
            session_id,
            total,
            ..Default::default()
        },
        seen,
        ..Default::default()
    };
    // Destination names reserved by this run. Two source folders can hold the same filename, and in
    // parallel neither copy exists yet when the other picks its name — without a shared claim both
    // would land on the same path and one would overwrite the other.
    let claimed: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::new());

    let mut done = 0usize;
    // Set when the host's fence reports the catalog gone; aborts chunks and pairing alike.
    let mut stale = false;
    // `committed()` fires once, on the first catalog insert of the run — the host's "something
    // real happened, don't discard the session" signal.
    let mut commit_notified = false;
    for chunk in files.chunks(CHUNK) {
        if control.should_stop() {
            st.stats.interrupted = true;
            st.stats.not_processed = total - done;
            break;
        }
        // Unlocked + parallel: hash, dedup-check, copy, verify, thumbnail/metadata. A per-file error
        // is recorded below and the import continues (a single bad file must not abort the run).
        let outcomes: Vec<Result<Outcome, ImportError>> = pool.install(|| {
            chunk
                .par_iter()
                .map(|p| {
                    process_one_unlocked(
                        thumbs,
                        p,
                        mode,
                        library_root,
                        &st.seen,
                        &claimed,
                        preview_edge,
                    )
                })
                .collect()
        });
        // A stale stop drops the remaining owned stages without touching final paths.
        for (src_path, outcome) in chunk.iter().zip(outcomes) {
            match commit_one(&ctx, &mut st, src_path, outcome) {
                Step::Done(row) => {
                    if row.is_some() && !commit_notified {
                        commit_notified = true;
                        control.committed();
                    }
                    done += 1;
                    progress(done, total, row.as_deref());
                }
                Step::Stale => {
                    stale = true;
                    break;
                }
            }
        }
        if stale {
            st.stats.interrupted = true;
            st.stats.not_processed = total - done;
            break;
        }
    }

    // A stale run skips the pairing pass: its inserts never landed, so there is nothing new to
    // link (and a link keyed on old paths would be a lie).
    if ctx.pairing_on && !stale {
        ctx.control.commit(&mut |_| {
            st.stats.paired = link_detected_pairs(db, files, &st.new_ids, &st.src_hashes);
        });
    }

    // A final FULL WAL commit syncs the session and all preceding photo,
    // pairing, metadata and mirror-intent writes. Restore the host's policy
    // under the same lock. Never replay a previous session's Move.
    let mut durable = None;
    let mut finish = Ok(());
    let fresh = ctx.control.commit(&mut |_| {
        let guard = db.lock().expect("import: db mutex poisoned");
        let conn = &guard.conn;
        let policy = if st.moves.is_empty() {
            None
        } else {
            move_commit_policy(conn)
        };
        finish = finish_session(conn, &st.stats);
        if let Some((sync, full)) = policy {
            if finish.is_ok() {
                durable = conn.path().filter(|p| !p.is_empty()).map(PathBuf::from);
            }
            let _ = conn.pragma_update(None, "synchronous", sync);
            let _ = conn.pragma_update(None, "fullfsync", full);
        }
    });
    finish?;
    let pairs_complete = !ctx.pairing_on
        || st.moves.is_empty()
        || st.stats.paired
            == pair::detect_pairs(files)
                .iter()
                .map(|p| p.secondaries.len())
                .sum::<usize>();
    if !fresh {
        durable = None;
    }
    move_source::complete(&ctx, &mut st.stats, st.moves, durable, pairs_complete);
    Ok(st.stats)
}

fn move_commit_policy(conn: &Connection) -> Option<(i64, i64)> {
    let query = |name| {
        conn.pragma_query_value(None, name, |r| r.get::<_, i64>(0))
            .ok()
    };
    let sync = query("synchronous")?;
    let full = query("fullfsync")?;
    let journal = conn
        .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
        .ok()?;
    if journal != "wal" {
        return None;
    }
    if conn
        .execute_batch("PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;")
        .is_ok()
        && query("synchronous") == Some(2)
        && query("fullfsync") == Some(1)
    {
        return Some((sync, full));
    }
    let _ = conn.pragma_update(None, "synchronous", sync);
    let _ = conn.pragma_update(None, "fullfsync", full);
    None
}

/// Outcome of cataloguing one file, distinguishing "not added" from "cannot ever be added".
enum Step {
    /// File handled — added, skipped, or failed. Carries the freshly inserted row (boxed: it
    /// dwarfs the other variants) for the live grid update, `None` otherwise.
    Done(Option<Box<ImageRow>>),
    /// The host's fence reported this run's catalog reset/replaced: nothing was written for this
    /// file, and no later commit of this run can land either.
    Stale,
}

/// Catalog one file's outcome (brief locks only), advancing `st` in input order. Returns the freshly
/// inserted row for the live grid update, or `None` for a skip/failure.
fn commit_one(
    ctx: &CommitCtx<'_>,
    st: &mut RunState,
    src_path: &Path,
    outcome: Result<Outcome, ImportError>,
) -> Step {
    let outcome = match outcome {
        Ok(o) => o,
        Err(e) => {
            st.stats.failed += 1;
            st.stats
                .failures
                .push(format!("{} — {e}", src_path.display()));
            if !matches!(&e, ImportError::Sidecar(_))
                && record_source_failure(ctx.db, src_path, &failure_facts(&e), ctx.imported_at)
            {
                st.stats.unsupported += 1;
            }
            return Step::Done(None);
        }
    };

    match outcome {
        Outcome::Skip(h) => {
            if ctx.pairing_on {
                st.src_hashes.insert(src_path.to_path_buf(), h);
            }
            st.stats.skipped += 1;
            Step::Done(None)
        }
        Outcome::Unsupported(err) => {
            // No copy was made and the source is untouched — only the record is written.
            st.stats.failed += 1;
            st.stats.unsupported += 1;
            st.stats
                .failures
                .push(format!("{} — {err}", src_path.display()));
            record_source_failure(
                ctx.db,
                src_path,
                &FailureFacts::from_raw(&err),
                ctx.imported_at,
            );
            Step::Done(None)
        }
        Outcome::Ready {
            processed,
            publication,
            src_hash,
            src_to_trash,
        } => commit_ready(
            ctx,
            st,
            src_path,
            *processed,
            src_hash,
            src_to_trash,
            *publication,
        ),
    }
}

/// Catalog a processed file: relink-or-insert (inside the host's fence), stamp the session, then
/// (Move only) trash the source.
fn commit_ready(
    ctx: &CommitCtx<'_>,
    st: &mut RunState,
    src_path: &Path,
    processed: ProcessedImage,
    src_hash: [u8; 32],
    src_to_trash: Option<PathBuf>,
    mut publication: Publication,
) -> Step {
    // An in-chunk duplicate never publishes a file, and never trashes its source.
    if st.seen.contains(&src_hash) {
        if ctx.pairing_on {
            st.src_hashes.insert(src_path.to_path_buf(), src_hash);
        }
        st.stats.skipped += 1;
        return Step::Done(None);
    }

    match insert_catalog_row(ctx, src_path, &processed, &mut publication) {
        CatalogStep::Stale => Step::Stale,
        CatalogStep::Committed(Ok(Some((id, row)))) => {
            st.stats.added += 1;
            st.seen.insert(src_hash);
            if ctx.pairing_on {
                st.new_ids.insert(src_path.to_path_buf(), id);
            }
            if let Some(source) = src_to_trash {
                st.moves.push(move_source::Pending {
                    source,
                    original: publication.original,
                    dest: core_library::trash::TrashTarget {
                        id,
                        path: processed.path,
                        hash_hex: processed.content_hash_hex,
                    },
                    adopted: publication.adopted,
                    sidecar_hash: publication.sidecar_hash,
                });
            }
            Step::Done(row)
        }
        CatalogStep::Committed(Ok(None)) => {
            st.stats.skipped += 1;
            Step::Done(None)
        }
        CatalogStep::Committed(Err(error)) => {
            let detail = if publication.published || publication.adopted {
                format!(
                    "Copy at {}. Catalog changes rolled back. Retry import. {error}",
                    processed.path
                )
            } else {
                error.to_string()
            };
            st.stats
                .failures
                .push(format!("{} — {detail}", src_path.display()));
            st.stats.failed += 1;
            Step::Done(None)
        }
    }
}

/// Outcome of the fenced row write: `Ok(None)` = a byte-identical row is already `present`; the
/// `i64` is the relinked/inserted id and the boxed row its read-back for the live grid update.
type RowWrite = Result<Option<(i64, Option<Box<ImageRow>>)>, ImportError>;

/// Result of the fenced catalog write for one file.
enum CatalogStep {
    /// The fence was held and the write ran (`Ok(None)` = a byte-identical row is already
    /// `present`).
    Committed(RowWrite),
    /// The fence reported this run's catalog no longer current; the write never ran.
    Stale,
}

/// Run the catalog write for one file inside the host's publication fence. The catalog lock is
/// taken INSIDE the fence — that fixed lock order (fence first, then catalog lock) is what makes a
/// concurrent catalog reset/replacement race-free: the fence holder cannot be overtaken by a stale
/// writer that already holds the lock.
fn insert_catalog_row(
    ctx: &CommitCtx<'_>,
    src_path: &Path,
    processed: &ProcessedImage,
    publication: &mut Publication,
) -> CatalogStep {
    let mut result: Option<RowWrite> = None;
    let fresh = ctx.control.commit(&mut |events| {
        // No stage means a reference or a pre-existing, crash-recovered copy.
        // Confirm it still has the expected bytes after queueing, outside the DB lock.
        if publication.photo.is_none() {
            if let Err(error) =
                core_raw::verify_file(Path::new(&processed.path), &processed.content_hash_hex)
            {
                result = Some(Err(error.into()));
                return;
            }
        }
        if publication.sidecar.is_none() {
            let sc = core_library::sidecar::sidecar_path(&processed.path);
            match core_library::sidecar::verified_copy(&sc, &processed.content_hash_hex) {
                Ok(snapshot)
                    if snapshot.as_ref().map(|(sc, _)| sc) == publication.metadata.as_ref() => {}
                _ => {
                    result = Some(Err(ImportError::Sidecar(
                        "Destination metadata changed during import".into(),
                    )));
                    return;
                }
            }
        }
        let guard = ctx.db.lock().expect("import: db mutex poisoned");
        result = Some(write_catalog_row(
            ctx,
            &guard.conn,
            events,
            src_path,
            processed,
            publication,
        ));
    });
    if !fresh {
        return CatalogStep::Stale;
    }
    CatalogStep::Committed(result.unwrap_or_else(|| {
        Err(ImportError::Io(std::io::Error::other(
            "host commit() returned true without running the commit callback",
        )))
    }))
}

/// Recover a deleted-then-re-imported file by relinking its `missing` row (keeps id +
/// edits/keywords), else insert fresh; stamp the session; read the row back for the live grid
/// update. `Ok(None)` = a byte-identical row is already `present`. Runs while the fence is held.
fn write_catalog_row(
    ctx: &CommitCtx<'_>,
    conn: &Connection,
    events: &mut dyn SourceEvents,
    src_path: &Path,
    processed: &ProcessedImage,
    publication: &mut Publication,
) -> RowWrite {
    let tx = conn.unchecked_transaction()?;
    let conn = &tx;
    let conflict: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM images WHERE path=?1 AND content_hash<>?2)",
        params![processed.path, &processed.content_hash[..]],
        |r| r.get(0),
    )?;
    if conflict {
        return Err(std::io::Error::other("Destination belongs to another catalog photo").into());
    }
    let (present,missing): (i64,i64) = conn.query_row(
        "SELECT count(*) FILTER(WHERE status='present'),count(*) FILTER(WHERE status='missing') FROM images WHERE content_hash=?1",
        params![&processed.content_hash[..]],|r| Ok((r.get(0)?,r.get(1)?)))?;
    if present != 0 {
        return Ok(None);
    }
    if missing > 1 {
        return Err(std::io::Error::other(
            "Multiple missing catalog entries match this photo. Relink explicitly.",
        )
        .into());
    }
    let id = match relink_missing_image(conn, ctx.folder_id, ctx.imported_at, processed)? {
        Some(id) => id,
        None => match insert_image(conn, ctx.folder_id, ctx.imported_at, processed)? {
            Some(id) => id,
            None => return Ok(None),
        },
    };
    conn.execute(
        "UPDATE images SET import_session_id=?1 WHERE id=?2",
        params![ctx.session_id, id],
    )?;
    // Only the atomic name claims happen under the commit fence. A transaction
    // failure after publication leaves a complete file for a later verified retry.
    publication.publish(&processed.path)?;
    if let Some(sc) = &publication.metadata {
        core_library::sidecar::hydrate_snapshot(conn, id, &processed.path, sc)
            .map_err(|e| ImportError::Sidecar(e.to_string()))?;
    }
    let collection = ctx.options.apply(conn, id, ctx.collection.get())?;
    // The file indexed after all — drop any record of it failing, under both the source key (where
    // imports record) and the library copy's.
    let _ = core_library::clear_decode_failure(conn, &src_path.display().to_string());
    let _ = core_library::clear_decode_failure(conn, &processed.path);
    let row = image_by_id(conn, id)?.map(Box::new);
    tx.commit()?;
    ctx.collection.set(collection);
    events.source_changed(id, &processed.content_hash_hex, &processed.path);
    Ok(Some((id, row)))
}

/// Link each detected RAW+JPEG/HEIF group in `files` (one brief lock for the whole batch). Members
/// are resolved to catalog rows via this run's inserts first, then by content hash — so a companion
/// pairs with a RAW that was skipped as already-present, or imported earlier. A group whose primary
/// cannot be resolved (import failed, or the RAW was not selected) is silently left unpaired: a
/// failed link must never fail the import. Returns the number of links made.
fn link_detected_pairs(
    db: &Mutex<Db>,
    files: &[PathBuf],
    new_ids: &HashMap<PathBuf, i64>,
    src_hashes: &HashMap<PathBuf, [u8; 32]>,
) -> usize {
    let groups = pair::detect_pairs(files);
    if groups.is_empty() {
        return 0;
    }
    let guard = db.lock().expect("import: db mutex poisoned");
    let conn = &guard.conn;
    let resolve = |path: &PathBuf| -> Option<i64> {
        if let Some(id) = new_ids.get(path) {
            return Some(*id);
        }
        let hash = src_hashes.get(path)?;
        conn.query_row(
            "SELECT id FROM images WHERE content_hash = ?1 AND status = 'present'",
            params![&hash[..]],
            |r| r.get::<_, i64>(0),
        )
        .ok()
    };

    let mut linked = 0;
    for group in groups {
        let Some(primary_id) = resolve(&group.primary) else {
            continue;
        };
        for secondary in &group.secondaries {
            if let Some(secondary_id) = resolve(secondary) {
                if core_library::link_pair(conn, primary_id, secondary_id).unwrap_or(false) {
                    linked += 1;
                }
            }
        }
    }
    linked
}

/// List the importable RAW files under `source` from filesystem metadata ONLY — no file reads, no
/// hashing, no decode — so listing a whole card returns in milliseconds. Every file starts `Pending`;
/// [`dedup_scan`] resolves the real dedup status in the background. Thumbnails load lazily per file
/// via `import_thumb`.
pub fn list_source(source: &Path, recursive: bool) -> Vec<SourceFile> {
    let paths = core_library::enumerate_raws(source, recursive);
    // Path-only RAW+JPEG/HEIF grouping, so the dialog can offer the pairing choice up front.
    let roles = pair::pair_roles(&pair::detect_pairs(&paths));
    paths
        .into_iter()
        .map(|path| {
            let pair = roles.get(&path);
            SourceFile {
                filename: path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file.raw")
                    .to_string(),
                size_bytes: std::fs::metadata(&path)
                    .map(|m| m.len() as i64)
                    .unwrap_or(0),
                mtime: file_mtime_epoch(&path),
                status: SourceStatus::Pending,
                kind: core_library::image_kind(&path).to_string(),
                pair_key: pair.map(|(k, _)| k.clone()),
                pair_role: pair.map(|(_, r)| (*r).to_string()),
                path: path.display().to_string(),
            }
        })
        .collect()
}

/// Files hashed per [`dedup_scan`] batch — also the progress-callback granularity (unchanged).
const DEDUP_CHUNK: usize = 24;

/// Hashing workers for [`dedup_scan`]. Deliberately small: the scan runs in the background while the
/// user browses the staged card, and it is bound by reads from one (often slow) card reader.
const DEDUP_THREADS: usize = 4;

/// Hash-verify each path's dedup status against the catalog (`present_hashes`) and the rest of the
/// batch. **Size prefilter:** a file is only read+hashed when its size collides with a catalog file
/// or another batch file — a size unique everywhere can't be a byte-duplicate, so it's `New` with no
/// I/O. This keeps a full-card check to reading only the genuine candidates. `progress(done, total,
/// &newly_resolved)` fires periodically so the UI updates live.
///
/// Hashing is a pure read + BLAKE3 with no shared state, so a batch is hashed in parallel; the
/// verdicts are then assigned **sequentially in input order**, because "first occurrence wins /
/// later ones are `DuplicateBatch`" is order-dependent. Output order and verdicts are identical to
/// the fully sequential version.
pub fn dedup_scan<F>(
    paths: &[PathBuf],
    present_hashes: &HashSet<[u8; 32]>,
    present_sizes: &HashSet<i64>,
    progress: F,
) -> Vec<DedupResult>
where
    F: Fn(usize, usize, &[DedupResult]),
{
    let total = paths.len();

    // Size histogram of the batch (cheap fs metadata) — drives the "needs hashing?" prefilter.
    let mut size_of: Vec<i64> = Vec::with_capacity(total);
    let mut batch_size_count: std::collections::HashMap<i64, usize> =
        std::collections::HashMap::new();
    for p in paths {
        let sz = std::fs::metadata(p).map(|m| m.len() as i64).unwrap_or(0);
        *batch_size_count.entry(sz).or_insert(0) += 1;
        size_of.push(sz);
    }
    let needs_hash = |i: usize| -> bool {
        let size = size_of[i];
        present_sizes.contains(&size) || batch_size_count.get(&size).copied().unwrap_or(0) > 1
    };

    // A private pool keeps a background scan off every core. If one cannot be built we simply hash
    // on the global pool — a thread-pool shortage must not fail a dedup preview.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(DEDUP_THREADS)
        .build()
        .ok();

    let mut seen_batch: HashSet<[u8; 32]> = HashSet::new();
    let mut out: Vec<DedupResult> = Vec::with_capacity(total);
    let mut done = 0usize;

    for chunk in paths.chunks(DEDUP_CHUNK) {
        let base = done;
        // `None` = "not a hash candidate" (unique size) or "unreadable"; both classify as New.
        let hash_chunk = || -> Vec<Option<[u8; 32]>> {
            chunk
                .par_iter()
                .enumerate()
                .map(|(k, p)| {
                    if !needs_hash(base + k) {
                        return None;
                    }
                    // Unreadable here → New; the commit re-verifies and counts any real failure.
                    hash_file(p).ok().map(|(h, _)| h)
                })
                .collect()
        };
        let hashes = match &pool {
            Some(p) => p.install(hash_chunk),
            None => hash_chunk(),
        };

        let mut batch: Vec<DedupResult> = Vec::with_capacity(chunk.len());
        for (k, path) in chunk.iter().enumerate() {
            let status = match hashes[k] {
                None => SourceStatus::New,
                Some(h) => {
                    if present_hashes.contains(&h) {
                        SourceStatus::DuplicateLibrary
                    } else if !seen_batch.insert(h) {
                        SourceStatus::DuplicateBatch
                    } else {
                        SourceStatus::New
                    }
                }
            };
            batch.push(DedupResult {
                path: path.display().to_string(),
                status,
            });
        }
        done += chunk.len();
        progress(done, total, &batch);
        out.extend(batch);
    }
    out
}

/// Catalog facts for an import failure. `core-import`'s errors wrap a RAW decode failure one level
/// deeper than `core-library`'s, and an I/O failure is worth distinguishing from "something else".
fn failure_facts(err: &ImportError) -> FailureFacts {
    let fallback = match err {
        ImportError::Io(_) => core_raw::FailureKind::Io,
        _ => core_raw::FailureKind::Other,
    };
    FailureFacts::new(err.as_raw(), fallback, err.to_string())
}

/// Record a per-file import failure against the SOURCE path (`folder_id` is NULL — a card is not a
/// watched library folder). Returns `true` when the file is permanently unsupported. Best-effort:
/// neither the lock nor the write may fail an import that is otherwise fine.
fn record_source_failure(db: &Mutex<Db>, src_path: &Path, facts: &FailureFacts, at: i64) -> bool {
    let Ok(guard) = db.lock() else { return false };
    core_library::record_failure_facts(&guard.conn, None, src_path, facts, at).unwrap_or(false)
}

/// Check the generated suffixes too. A publication that lost its transaction
/// may have had a name collision. Never choose between two plausible copies.
fn destination(
    dir: &Path,
    filename: &str,
    expected: &[u8; 32],
    size: u64,
    claimed: &Mutex<HashSet<PathBuf>>,
) -> std::io::Result<(PathBuf, bool)> {
    let path = Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let mut existing = None;
    for n in 0.. {
        let cand = match n {
            0 => dir.join(filename),
            _ if ext.is_empty() => dir.join(format!("{stem}_{n}")),
            _ => dir.join(format!("{stem}_{n}.{ext}")),
        };
        match cand.symlink_metadata() {
            Ok(m) => {
                if m.is_file()
                    && m.len() == size
                    && hash_file(&cand)?.0 == *expected
                    && existing.replace(cand).is_some()
                {
                    return Err(std::io::Error::other(
                        "Multiple identical destinations. Choose a file to relink.",
                    ));
                }
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if let Some(copy) = existing {
            return Ok((copy, true));
        }
        let sc = core_library::sidecar::sidecar_path(&cand.display().to_string());
        match sc.symlink_metadata() {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // File checks are advisory. persist_noclobber makes the final claim.
        if claimed
            .lock()
            .expect("import: claim mutex poisoned")
            .insert(cand.clone())
        {
            return Ok((cand, false));
        }
    }
    unreachable!()
}

/// Unlocked per-file work: read → hash → dedup-check → (write + hash-verify) → thumbnail/metadata.
/// Touches only the filesystem + CPU; never the DB. Runs in parallel across a chunk, so `seen` is a
/// read-only snapshot (duplicates *within* a chunk are resolved by the catalog step) and every
/// destination name is reserved through `claimed`. Returns what the caller should catalog (or skip).
///
/// The source is read exactly ONCE and the buffer then serves the hash, the "can we open this?"
/// metadata probe, the bytes written to the destination, and the final metadata/thumbnail pass. The
/// only other full read is `hash_file` over the freshly written temp file — the on-disk verification
/// that the copy is byte-identical, which by definition cannot be done from memory.
fn process_one_unlocked(
    thumbs: &ThumbCache,
    src_path: &Path,
    mode: ImportMode,
    library_root: &Path,
    seen: &HashSet<[u8; 32]>,
    claimed: &Mutex<HashSet<PathBuf>>,
    preview_edge: Option<u32>,
) -> Result<Outcome, ImportError> {
    let original = move_source::Stamp::read(src_path);
    let bytes = Arc::new(std::fs::read(src_path)?);
    let src_hash = content_hash(&bytes);
    if seen.contains(&src_hash) {
        return Ok(Outcome::Skip(src_hash)); // already in library (or imported this run)
    }

    // Decode metadata once at the source. In particular a file with no EXIF date
    // must keep its source mtime, even when the copy was written on a different day.
    let mut processed = match process_bytes(
        src_path,
        bytes.clone(),
        src_hash,
        thumbs,
        THUMB_SIZE,
        preview_edge,
    ) {
        Ok(p) => p,
        Err(core_library::LibError::Raw(e)) if e.kind() == core_raw::FailureKind::Unsupported => {
            return Ok(Outcome::Unsupported(e))
        }
        Err(e) => return Err(e.into()),
    };
    let mut publication = Publication {
        original,
        ..Default::default()
    };
    let source_sidecar = core_library::sidecar::sidecar_path(&processed.path);
    let incoming =
        core_library::sidecar::verified_copy(&source_sidecar, &processed.content_hash_hex)
            .map_err(|e| ImportError::Sidecar(e.to_string()))?;
    publication.sidecar_hash = incoming
        .as_ref()
        .map(|(_, data)| core_raw::hex(&content_hash(data)));
    let mut src_to_trash = None;
    if !matches!(mode, ImportMode::Reference) {
        let subdir = processed
            .meta
            .capture_date
            .map(date_subpath)
            .unwrap_or_else(|| "unknown/unknown".into());
        let dest_dir = library_root.join(subdir);
        std::fs::create_dir_all(&dest_dir)?;
        let filename = &processed.original_filename;
        let (dest, adopted) =
            destination(&dest_dir, filename, &src_hash, bytes.len() as u64, claimed)?;
        publication.adopted = adopted;
        if !adopted {
            publication.photo = Some(stage_bytes(&dest_dir, &bytes, &src_hash)?);
        }
        let target = core_library::sidecar::sidecar_path(&dest.display().to_string());
        let previous = core_library::sidecar::verified_copy(&target, &processed.content_hash_hex)
            .map_err(|e| ImportError::Sidecar(e.to_string()))?;
        match (incoming, previous) {
            (Some((_, a)), Some((_, b))) if a != b => {
                return Err(ImportError::Sidecar(
                    "Different edit copies exist at source and destination".into(),
                ))
            }
            (Some((sc, data)), None) => {
                publication.sidecar = Some(
                    stage_bytes(&dest_dir, &data, &content_hash(&data))
                        .map_err(|e| ImportError::Sidecar(e.to_string()))?,
                );
                publication.metadata = Some(sc);
            }
            (_, Some((sc, _))) => publication.metadata = Some(sc),
            (None, None) => {}
        }
        processed.path = dest.display().to_string();
        if matches!(mode, ImportMode::Move) {
            src_to_trash = Some(src_path.to_path_buf());
        }
    } else {
        publication.metadata = incoming.map(|(sc, _)| sc);
    }
    Ok(Outcome::Ready {
        processed: Box::new(processed),
        publication: Box::new(publication),
        src_hash,
        src_to_trash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body this build cannot decode must be recognised BEFORE the copy — otherwise every
    /// unsupported RAW leaves an orphan in `library/YYYY/YYYY-MM-DD/` that no catalog row points at
    /// and no rescan can adopt.
    ///
    /// Junk bytes under a RAW extension are enough: rawler reports "No decoder found", which
    /// `core-raw` classifies as `FailureKind::Unsupported` (verified, not assumed) — the same class
    /// a real unknown body produces.
    #[test]
    fn an_undecodable_source_is_refused_before_anything_is_copied() {
        let src_dir = tempfile::tempdir().unwrap();
        let library = tempfile::tempdir().unwrap();
        let thumbdir = tempfile::tempdir().unwrap();
        let thumbs = ThumbCache::new(thumbdir.path()).unwrap();

        let src = src_dir.path().join("DSC_0001.NEF");
        std::fs::write(&src, vec![0x37u8; 4096]).unwrap();

        let outcome = process_one_unlocked(
            &thumbs,
            &src,
            ImportMode::Copy,
            library.path(),
            &HashSet::new(),
            &Mutex::new(HashSet::new()),
            None,
        )
        .expect("an undecodable file is an outcome, not an error");

        match outcome {
            Outcome::Unsupported(e) => {
                assert_eq!(e.kind(), core_raw::FailureKind::Unsupported);
            }
            _ => panic!("expected Outcome::Unsupported"),
        }
        assert!(src.exists(), "the source must be left exactly where it was");
        assert_eq!(
            std::fs::read_dir(library.path()).unwrap().count(),
            0,
            "nothing may be written into the library for a file we cannot open"
        );
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    #[test]
    fn concurrent_publication_claims_one_name_and_leaves_third_party_files_alone() {
        for other in [b"red".as_slice(), b"green"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("photo.png");
            let sentinel = root.path().join("photo.png.part");
            std::fs::write(&sentinel, b"someone else").unwrap();
            let ready = std::sync::Barrier::new(2);
            let publish = |data: &[u8]| {
                let photo = stage_bytes(root.path(), data, &content_hash(data)).unwrap();
                ready.wait();
                Publication {
                    photo: Some(photo),
                    ..Default::default()
                }
                .publish(path.to_str().unwrap())
            };
            std::thread::scope(|s| {
                let a = s.spawn(|| publish(b"red"));
                let b = publish(other);
                assert_ne!(a.join().unwrap().is_ok(), b.is_ok());
            });
            assert!(matches!(
                std::fs::read(&path).unwrap().as_slice(),
                b"red" | b"green"
            ));
            assert_eq!(std::fs::read(sentinel).unwrap(), b"someone else");
            assert!(stage_bytes(root.path(), b"broken", &content_hash(b"good")).is_err());
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
        }
    }
}

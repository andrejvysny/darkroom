//! core-db — SQLite catalog (Rust-owned). Frontend never opens the DB directly.
//!
//! Schema lives in `migrations/001_init.sql` and is applied via `rusqlite_migration`.
//! The app layer wraps [`Db`] in a `Mutex` inside Tauri `State`.

pub mod backup;
pub mod error;
mod owner;

pub use error::DbError;
// Re-export so downstream crates link the exact same rusqlite (avoids libsqlite3-sys conflicts).
pub use rusqlite;

use rusqlite::Connection;
use rusqlite_migration::{Migrations, M};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Ordered migration SQL. `to_latest` sets `PRAGMA user_version` to the count applied, so the slice
/// length is also the latest schema version (see [`LATEST_SCHEMA_VERSION`]). Append new files here.
const MIGRATION_SQL: &[&str] = &[
    include_str!("../migrations/001_init.sql"),
    include_str!("../migrations/002_keyword_unique.sql"),
    include_str!("../migrations/003_scale.sql"),
    include_str!("../migrations/004_phash.sql"),
    include_str!("../migrations/005_analysis.sql"),
    include_str!("../migrations/006_labels.sql"),
    include_str!("../migrations/007_user_events.sql"),
    include_str!("../migrations/008_presence.sql"),
    include_str!("../migrations/009_integrity.sql"),
    include_str!("../migrations/010_faces.sql"),
    include_str!("../migrations/011_imported_index.sql"),
    include_str!("../migrations/012_analysis_stage_index.sql"),
    include_str!("../migrations/013_face_marker_reconcile.sql"),
    include_str!("../migrations/014_similarity_features.sql"),
    include_str!("../migrations/015_presets.sql"),
    include_str!("../migrations/016_develop_snapshots.sql"),
    include_str!("../migrations/017_image_format.sql"),
    include_str!("../migrations/018_panorama.sql"),
    include_str!("../migrations/019_pano_detect.sql"),
    include_str!("../migrations/020_hdr_sources.sql"),
    include_str!("../migrations/021_image_pairs.sql"),
    include_str!("../migrations/022_image_stage_attempt.sql"),
    include_str!("../migrations/023_clip_embedding.sql"),
    include_str!("../migrations/024_suggestions.sql"),
    include_str!("../migrations/025_decode_failure.sql"),
    include_str!("../migrations/026_sidecar_outbox.sql"),
    include_str!("../migrations/027_sidecar_outbox_schedule.sql"),
];

/// Highest schema version this build understands (= number of migrations). A catalog whose
/// `user_version` exceeds this was written by a newer build and is refused (downgrade guard).
/// Public so tests and callers can speak about "one version ahead of us" without hardcoding a
/// number that changes with every migration.
pub const LATEST_SCHEMA_VERSION: i64 = MIGRATION_SQL.len() as i64;

static MIGRATIONS: LazyLock<Migrations<'static>> =
    LazyLock::new(|| Migrations::new(MIGRATION_SQL.iter().map(|s| M::up(s)).collect()));

/// Owns a single SQLite connection to the catalog.
pub struct Db {
    pub conn: Connection,
    // Dropped after the connection, including when a worker holds the last Arc.
    _owner: Option<std::fs::File>,
}

impl Db {
    /// Open (or create) the catalog at `path`, apply connection pragmas, and migrate to latest.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        let (path, owner) = owner::acquire(path)?;
        let mut conn = Self::connect(&path)?;
        MIGRATIONS.to_latest(&mut conn)?;
        Ok(Self {
            conn,
            _owner: Some(owner),
        })
    }

    /// [`Db::open`], except that upgrading an EXISTING catalog first takes a safety snapshot of it
    /// as it was, into `backups_dir`. Returns the catalog plus the snapshot path — `Some` only when
    /// migrations actually had to run, i.e. the file already existed with `0 < user_version <
    /// LATEST_SCHEMA_VERSION`.
    ///
    /// The snapshot is a pre-condition, not a courtesy: a failed backup aborts the open with an
    /// error and the catalog is left untouched at its old version. Migrations are irreversible (no
    /// down scripts, `ALTER TABLE`/`CREATE TABLE` only), so without this copy one bad migration on
    /// a user's only catalog means data loss. A brand-new catalog has nothing to lose, and an
    /// already-current one is not rewritten, so neither produces a backup.
    pub fn open_with_upgrade_backup(
        path: &Path,
        backups_dir: &Path,
    ) -> Result<(Self, Option<PathBuf>), DbError> {
        let (path, owner) = owner::acquire(path)?;
        let mut conn = Self::connect(&path)?;
        // `connect` already refused a version beyond ours, so anything below it that is not 0 is a
        // real catalog awaiting migration. A freshly created file reports 0 and is skipped.
        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let snapshot = if user_version > 0 && user_version < LATEST_SCHEMA_VERSION {
            Some(backup::backup_pre_upgrade(
                &conn,
                backups_dir,
                LATEST_SCHEMA_VERSION,
            )?)
        } else {
            None
        };
        MIGRATIONS.to_latest(&mut conn)?;
        Ok((
            Self {
                conn,
                _owner: Some(owner),
            },
            snapshot,
        ))
    }

    /// Open `path`, apply the connection pragmas, and run the integrity + downgrade gates — WITHOUT
    /// migrating. Shared by [`Db::open`] and [`Db::open_with_upgrade_backup`] so the gates can
    /// never drift apart, and so an upgrade backup is only ever taken from a connection that passed
    /// both (a corrupt catalog never gets a snapshot promoted to "your backup").
    fn connect(path: &Path) -> Result<Connection, DbError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -32000;",
        )?;
        // Integrity gate: fail loudly on a corrupt catalog (so the app can offer to rebuild from
        // sidecars) instead of silently operating on damaged data. `quick_check` is the fast
        // structural pass; a healthy (or empty/new) DB returns the single row "ok".
        let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(DbError::Corrupt(check));
        }
        // Downgrade guard: refuse a catalog written by a newer build — running newer schema on older
        // code (or "migrating down") would corrupt it.
        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_version > LATEST_SCHEMA_VERSION {
            return Err(DbError::SchemaTooNew {
                found: user_version,
                supported: LATEST_SCHEMA_VERSION,
            });
        }
        Ok(conn)
    }

    /// Delete every row from every catalog table, keeping the schema (and migration `user_version`)
    /// intact, then reclaim the freed pages. Used by the "reset catalog" action — it wipes the
    /// index/metadata/settings only; files on disk are never touched.
    pub fn wipe(&mut self) -> Result<(), DbError> {
        // Table names come from sqlite_master (trusted), not user input — safe to interpolate.
        let tables: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(Result::ok).collect()
        };
        // FKs off so deletion order across referencing tables doesn't matter.
        self.conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
        let wiped = (|| {
            let tx = self.conn.transaction()?;
            for t in &tables {
                tx.execute(&format!("DELETE FROM \"{t}\""), [])?;
            }
            tx.commit()
        })();
        // ALWAYS restore enforcement, even if the wipe errored mid-way. This is the single
        // process-wide connection (see `state.rs`), so leaving `foreign_keys` OFF would silently
        // break every later cascade delete (dedup resolve, keyword/collection delete) for the rest
        // of the session — orphaned child rows with no surfaced error.
        self.conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        wiped?;
        // VACUUM cannot run inside a transaction — reclaim pages now the rows are gone.
        self.conn.execute_batch("VACUUM;")?;
        Ok(())
    }

    /// In-memory catalog for tests.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        MIGRATIONS.to_latest(&mut conn)?;
        Ok(Self { conn, _owner: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_valid() {
        assert!(MIGRATIONS.validate().is_ok());
    }

    #[test]
    fn migration_017_adds_format_column() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(LATEST_SCHEMA_VERSION, 27, "expected 27 migrations");
        let has_format: bool = db
            .conn
            .prepare("SELECT 1 FROM pragma_table_info('images') WHERE name = 'format'")
            .unwrap()
            .exists([])
            .unwrap();
        assert!(
            has_format,
            "images.format column missing after migration 017"
        );
    }

    /// Inserts a folder + an image row (owned by that folder) and returns the image id. Mirrors the
    /// minimal-columns insert helper style used by the `core-library` integration tests (only the
    /// `NOT NULL` columns are set; everything else takes its default/NULL).
    fn insert_folder_and_image(conn: &Connection, tag: u8) -> i64 {
        conn.execute(
            "INSERT INTO folders(path, added_at) VALUES (?1, 0)",
            rusqlite::params![format!("/lib/folder{tag}")],
        )
        .unwrap();
        let folder_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO images(content_hash, file_size, path, folder_id, original_filename, status, imported_at)
             VALUES (?1, 1, ?2, ?3, ?4, 'present', 0)",
            rusqlite::params![vec![tag; 32], format!("/lib/{tag}.cr3"), folder_id, format!("{tag}.cr3")],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn migration_018_adds_panorama_sources() {
        let db = Db::open_in_memory().unwrap();

        // (a) Deleting the pano (parent) image cascades to the link row.
        let pano1 = insert_folder_and_image(&db.conn, 1);
        let src1 = insert_folder_and_image(&db.conn, 2);
        db.conn
            .execute(
                "INSERT INTO panorama_sources(pano_image_id, source_image_id, position) VALUES (?1, ?2, 0)",
                rusqlite::params![pano1, src1],
            )
            .unwrap();
        db.conn
            .execute("DELETE FROM images WHERE id = ?1", rusqlite::params![pano1])
            .unwrap();
        let links: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM panorama_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            links, 0,
            "deleting the pano image must cascade-delete its panorama_sources link row"
        );

        // (b) Deleting a source image cascades to the link row but leaves the pano image intact.
        let pano2 = insert_folder_and_image(&db.conn, 3);
        let src2 = insert_folder_and_image(&db.conn, 4);
        db.conn
            .execute(
                "INSERT INTO panorama_sources(pano_image_id, source_image_id, position) VALUES (?1, ?2, 0)",
                rusqlite::params![pano2, src2],
            )
            .unwrap();
        db.conn
            .execute("DELETE FROM images WHERE id = ?1", rusqlite::params![src2])
            .unwrap();
        let links2: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM panorama_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            links2, 0,
            "deleting a source image must cascade-delete its panorama_sources link row"
        );
        let pano_still_present: bool = db
            .conn
            .prepare("SELECT 1 FROM images WHERE id = ?1")
            .unwrap()
            .exists(rusqlite::params![pano2])
            .unwrap();
        assert!(
            pano_still_present,
            "the pano image itself must survive its source frame's deletion"
        );
    }

    #[test]
    fn migration_019_pano_detect_cascades() {
        let db = Db::open_in_memory().unwrap();

        let image_a = insert_folder_and_image(&db.conn, 1);
        let image_b = insert_folder_and_image(&db.conn, 2);

        db.conn
            .execute(
                "INSERT INTO pano_detect_groups(member_key, algo_version, confidence, detected_at, merged_image_id)
                 VALUES ('k1', 'v1', 1.5, 0, ?1)",
                rusqlite::params![image_b],
            )
            .unwrap();
        let group_id = db.conn.last_insert_rowid();
        db.conn
            .execute(
                "INSERT INTO pano_detect_members(group_id, image_id, position) VALUES (?1, ?2, 0)",
                rusqlite::params![group_id, image_a],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO pano_detect_scan(image_id, algo_version, scanned_at) VALUES (?1, 'v1', 0)",
                rusqlite::params![image_a],
            )
            .unwrap();

        // (a) Deleting a member image cascades both its membership row and its scan marker.
        db.conn
            .execute(
                "DELETE FROM images WHERE id = ?1",
                rusqlite::params![image_a],
            )
            .unwrap();
        let members: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM pano_detect_members", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            members, 0,
            "deleting a member image must cascade-delete its pano_detect_members row"
        );
        let scans: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM pano_detect_scan", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            scans, 0,
            "deleting a member image must cascade-delete its pano_detect_scan row"
        );

        // (b) Deleting the merged image sets merged_image_id NULL but leaves the group row intact.
        db.conn
            .execute(
                "DELETE FROM images WHERE id = ?1",
                rusqlite::params![image_b],
            )
            .unwrap();
        let merged_image_id: Option<i64> = db
            .conn
            .query_row(
                "SELECT merged_image_id FROM pano_detect_groups WHERE id = ?1",
                rusqlite::params![group_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            merged_image_id, None,
            "deleting the merged image must null out pano_detect_groups.merged_image_id"
        );

        // (c) member_key is UNIQUE — a second group with the same key must fail to insert.
        let dup = db.conn.execute(
            "INSERT INTO pano_detect_groups(member_key, algo_version, confidence, detected_at) VALUES ('k1', 'v2', 0.5, 1)",
            [],
        );
        assert!(
            dup.is_err(),
            "inserting a second group with a duplicate member_key must violate the UNIQUE constraint"
        );
    }

    #[test]
    fn migration_020_hdr_sources_cascades() {
        let db = Db::open_in_memory().unwrap();

        // (a) Deleting the merged (parent) image cascades to the link row.
        let hdr1 = insert_folder_and_image(&db.conn, 1);
        let src1 = insert_folder_and_image(&db.conn, 2);
        db.conn
            .execute(
                "INSERT INTO hdr_sources(hdr_image_id, source_image_id, position, relative_ev)
                 VALUES (?1, ?2, 0, -1.0)",
                rusqlite::params![hdr1, src1],
            )
            .unwrap();
        db.conn
            .execute("DELETE FROM images WHERE id = ?1", rusqlite::params![hdr1])
            .unwrap();
        let links: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM hdr_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            links, 0,
            "deleting the merged image must cascade-delete its hdr_sources link row"
        );

        // (b) Deleting a source image cascades to the link row but leaves the merged image intact.
        let hdr2 = insert_folder_and_image(&db.conn, 3);
        let src2 = insert_folder_and_image(&db.conn, 4);
        db.conn
            .execute(
                "INSERT INTO hdr_sources(hdr_image_id, source_image_id, position, relative_ev)
                 VALUES (?1, ?2, 0, 0.0)",
                rusqlite::params![hdr2, src2],
            )
            .unwrap();
        db.conn
            .execute("DELETE FROM images WHERE id = ?1", rusqlite::params![src2])
            .unwrap();
        let links2: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM hdr_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            links2, 0,
            "deleting a source image must cascade-delete its hdr_sources link row"
        );
        let hdr_still_present: bool = db
            .conn
            .prepare("SELECT 1 FROM images WHERE id = ?1")
            .unwrap()
            .exists(rusqlite::params![hdr2])
            .unwrap();
        assert!(
            hdr_still_present,
            "the merged image itself must survive its source frame's deletion"
        );

        // (c) position is unique per hdr_image_id, not globally: a different merge can reuse
        // position 0 (PRIMARY KEY is (hdr_image_id, position))...
        let hdr3 = insert_folder_and_image(&db.conn, 5);
        let src3 = insert_folder_and_image(&db.conn, 6);
        db.conn
            .execute(
                "INSERT INTO hdr_sources(hdr_image_id, source_image_id, position, relative_ev)
                 VALUES (?1, ?2, 0, 1.0)",
                rusqlite::params![hdr3, src3],
            )
            .unwrap();
        // ...but a second row at the SAME (hdr_image_id, position) must violate the PK.
        let src3b = insert_folder_and_image(&db.conn, 7);
        let dup_position = db.conn.execute(
            "INSERT INTO hdr_sources(hdr_image_id, source_image_id, position, relative_ev)
             VALUES (?1, ?2, 0, 2.0)",
            rusqlite::params![hdr3, src3b],
        );
        assert!(
            dup_position.is_err(),
            "a second source at the same (hdr_image_id, position) must violate the PRIMARY KEY"
        );
    }

    #[test]
    fn migration_021_image_pairs_constraints() {
        let db = Db::open_in_memory().unwrap();
        let raw = insert_folder_and_image(&db.conn, 1);
        let jpeg = insert_folder_and_image(&db.conn, 2);
        let heif = insert_folder_and_image(&db.conn, 3);

        // One RAW may carry several companions (CR3 + JPG + HIF).
        for sec in [jpeg, heif] {
            db.conn
                .execute(
                    "INSERT INTO image_pairs(secondary_image_id, primary_image_id, created_at)
                     VALUES (?1, ?2, 1)",
                    rusqlite::params![sec, raw],
                )
                .unwrap();
        }

        // (a) A companion belongs to exactly ONE primary — re-linking it must violate the PK.
        let other_raw = insert_folder_and_image(&db.conn, 4);
        assert!(
            db.conn
                .execute(
                    "INSERT INTO image_pairs(secondary_image_id, primary_image_id, created_at)
                     VALUES (?1, ?2, 1)",
                    rusqlite::params![jpeg, other_raw],
                )
                .is_err(),
            "a second primary for the same companion must violate the PRIMARY KEY"
        );

        // (b) Self-links are rejected by the CHECK.
        assert!(
            db.conn
                .execute(
                    "INSERT INTO image_pairs(secondary_image_id, primary_image_id, created_at)
                     VALUES (?1, ?1, 1)",
                    rusqlite::params![other_raw],
                )
                .is_err(),
            "an image paired to itself must violate the CHECK constraint"
        );

        // (c) Deleting a companion drops only its link row; the RAW and its other companion survive.
        db.conn
            .execute("DELETE FROM images WHERE id = ?1", rusqlite::params![jpeg])
            .unwrap();
        let left: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM image_pairs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            left, 1,
            "deleting a companion must cascade only its own link"
        );

        // (d) Deleting the RAW cascades away every remaining link, leaving the companions intact.
        db.conn
            .execute("DELETE FROM images WHERE id = ?1", rusqlite::params![raw])
            .unwrap();
        let left: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM image_pairs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "deleting the primary must cascade its link rows");
        let heif_present: bool = db
            .conn
            .prepare("SELECT 1 FROM images WHERE id = ?1")
            .unwrap()
            .exists(rusqlite::params![heif])
            .unwrap();
        assert!(
            heif_present,
            "the companion image itself must survive its primary's deletion"
        );
    }

    /// A real v21 → v22 upgrade over populated data: the backfill must reconstruct scan history
    /// from the tables that already recorded it, and must not invent history that was never kept.
    #[test]
    fn migration_022_backfills_from_existing_scan_history() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        MIGRATIONS.to_version(&mut conn, 21).unwrap();

        let img = insert_folder_and_image(&conn, 1);
        let other = insert_folder_and_image(&conn, 2);
        let ar = |image: i64, analyzer: &str, version: &str, ran_at: i64, status: &str| {
            conn.execute(
                "INSERT INTO analysis_results
                     (image_id, analyzer_id, model_version, ran_at, status, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, '{}')",
                rusqlite::params![image, analyzer, version, ran_at, status],
            )
            .unwrap();
        };
        // Same stage at two model versions — the NEWER attempt must win. Rows for superseded
        // versions accumulate (nothing deletes them), so picking arbitrarily would be wrong.
        ar(img, "object_detection", "v1", 100, "ok");
        ar(img, "object_detection", "v2", 200, "ok");
        // A different stage, and a failure that predates this table: never recorded, so the
        // backfill must not claim it succeeded.
        ar(img, "caption", "v1", 150, "ok");
        ar(other, "caption", "v1", 300, "error");
        conn.execute(
            "INSERT INTO pano_detect_scan(image_id, algo_version, scanned_at)
             VALUES (?1, 'panodetect-v1', 400)",
            rusqlite::params![img],
        )
        .unwrap();

        MIGRATIONS.to_version(&mut conn, 22).unwrap();

        let attempt = |image: i64, stage: &str| -> Option<(String, i64, String)> {
            conn.query_row(
                "SELECT model_version, attempted_at, status FROM image_stage_attempt
                  WHERE image_id = ?1 AND stage_id = ?2",
                rusqlite::params![image, stage],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()
        };
        assert_eq!(
            attempt(img, "object_detection"),
            Some(("v2".into(), 200, "ok".into())),
            "the newest successful attempt must win, with ITS model_version"
        );
        assert_eq!(
            attempt(img, "caption"),
            Some(("v1".into(), 150, "ok".into()))
        );
        assert_eq!(
            attempt(img, "panorama"),
            Some(("panodetect-v1".into(), 400, "ok".into())),
            "pano_detect_scan projects in as the `panorama` stage"
        );
        assert_eq!(
            attempt(other, "caption"),
            None,
            "an `error` row must NOT backfill as a successful attempt"
        );

        // STRICT: attempted_at is INTEGER, so a text timestamp is rejected outright.
        assert!(
            conn.execute(
                "INSERT INTO image_stage_attempt
                     (image_id, stage_id, model_version, attempted_at, status)
                 VALUES (?1, 'faces', 'v1', 'not-a-number', 'ok')",
                rusqlite::params![other],
            )
            .is_err(),
            "STRICT must reject a non-integer attempted_at"
        );
        // CHECK: only 'ok' / 'error'.
        assert!(
            conn.execute(
                "INSERT INTO image_stage_attempt
                     (image_id, stage_id, model_version, attempted_at, status)
                 VALUES (?1, 'faces', 'v1', 1, 'maybe')",
                rusqlite::params![other],
            )
            .is_err(),
            "status must be constrained to ok/error"
        );
        // PK (image_id, stage_id): one row per stage, latest wins on upsert.
        conn.execute(
            "INSERT OR REPLACE INTO image_stage_attempt
                 (image_id, stage_id, model_version, attempted_at, status, error)
             VALUES (?1, 'caption', 'v2', 999, 'error', 'onnx blew up')",
            rusqlite::params![img],
        )
        .unwrap();
        assert_eq!(
            attempt(img, "caption"),
            Some(("v2".into(), 999, "error".into())),
            "a later attempt replaces the earlier one for the same (image, stage)"
        );

        // FK cascade: deleting the image drops its attempt rows.
        conn.execute("DELETE FROM images WHERE id = ?1", rusqlite::params![img])
            .unwrap();
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM image_stage_attempt WHERE image_id = ?1",
                rusqlite::params![img],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "deleting an image must cascade its attempt rows");
    }

    /// v22 → v23: the embedding table, and the saved scan selection gaining the new stage.
    #[test]
    fn migration_023_adds_embeddings_to_a_saved_scan_selection() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        MIGRATIONS.to_version(&mut conn, 22).unwrap();

        let img = insert_folder_and_image(&conn, 1);
        let set_pref = |v: &str| {
            conn.execute(
                "INSERT OR REPLACE INTO app_meta(key, value) VALUES ('scan_stages', ?1)",
                rusqlite::params![v],
            )
            .unwrap();
        };
        set_pref(r#"["objects","captions"]"#);

        MIGRATIONS.to_version(&mut conn, 23).unwrap();

        let pref: String = conn
            .query_row(
                "SELECT value FROM app_meta WHERE key = 'scan_stages'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            pref, r#"["objects","captions","embeddings"]"#,
            "an existing selection must gain the new stage, not lose the old ones"
        );

        // STRICT: the vector column is a BLOB, so a text vector is rejected outright.
        assert!(
            conn.execute(
                "INSERT INTO image_embedding(image_id, dim, vector, model_tag, computed_at)
                 VALUES (?1, 512, 'not-a-blob', 'tag', 0)",
                rusqlite::params![img],
            )
            .is_err(),
            "STRICT must reject a non-BLOB vector"
        );
        conn.execute(
            "INSERT INTO image_embedding(image_id, dim, vector, model_tag, computed_at)
             VALUES (?1, 2, ?2, 'tag', 5)",
            rusqlite::params![img, vec![0u8; 8]],
        )
        .unwrap();
        conn.execute("DELETE FROM images WHERE id = ?1", rusqlite::params![img])
            .unwrap();
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM image_embedding", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "deleting an image must cascade its embedding");
    }

    /// The pref bump is a one-way edit over user data, so it must never corrupt a value it does not
    /// understand, and must not run twice.
    #[test]
    fn migration_023_leaves_junk_and_already_ticked_selections_alone() {
        for (before, after) in [
            // Unparseable → left for `scan_stages()` to fall back on the defaults.
            ("not json at all", "not json at all"),
            // Valid JSON but not an array (a downgraded/hand-edited catalog).
            (r#"{"objects":true}"#, r#"{"objects":true}"#),
            // Already ticked (re-run / a catalog written by a newer build then downgraded).
            (r#"["embeddings"]"#, r#"["embeddings"]"#),
        ] {
            let mut conn = Connection::open_in_memory().unwrap();
            MIGRATIONS.to_version(&mut conn, 22).unwrap();
            conn.execute(
                "INSERT INTO app_meta(key, value) VALUES ('scan_stages', ?1)",
                rusqlite::params![before],
            )
            .unwrap();
            MIGRATIONS.to_version(&mut conn, 23).unwrap();
            let got: String = conn
                .query_row(
                    "SELECT value FROM app_meta WHERE key = 'scan_stages'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(got, after);
        }
    }

    /// v23 → v24: the suggestion model history + per-image scores.
    #[test]
    fn migration_024_suggestion_tables_constrain_and_cascade() {
        let db = Db::open_in_memory().unwrap();
        let img = insert_folder_and_image(&db.conn, 1);
        db.conn
            .execute(
                "INSERT INTO suggestion_model
                     (created_at, model_json, feature_version, embedding_model_tag,
                      n_pos, n_neg, cv_auc, cv_auprc)
                 VALUES (0, '{}', 1, 'mobileclip-s1-v1', 12, 20, 0.8, 0.7)",
                [],
            )
            .unwrap();
        let model_id = db.conn.last_insert_rowid();

        // CHECK: only the three flag values the UI can render.
        assert!(
            db.conn
                .execute(
                    "INSERT INTO image_suggestion(image_id, model_id, score, suggested, scored_at)
                     VALUES (?1, ?2, 0.9, 'maybe', 0)",
                    rusqlite::params![img, model_id],
                )
                .is_err(),
            "suggested must be constrained to none/pick/reject"
        );
        db.conn
            .execute(
                "INSERT INTO image_suggestion(image_id, model_id, score, suggested, scored_at)
                 VALUES (?1, ?2, 0.9, 'pick', 7)",
                rusqlite::params![img, model_id],
            )
            .unwrap();

        // Deleting the image drops its score; the model row (an audit trail) survives.
        db.conn
            .execute("DELETE FROM images WHERE id = ?1", rusqlite::params![img])
            .unwrap();
        let scores: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM image_suggestion", [], |r| r.get(0))
            .unwrap();
        assert_eq!(scores, 0, "deleting an image must cascade its suggestion");
        let models: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM suggestion_model", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            models, 1,
            "the trained model must outlive its scored images"
        );
    }

    #[test]
    fn opens_and_creates_all_tables() {
        let db = Db::open_in_memory().unwrap();
        let mut names: Vec<String> = db
            .conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        names.sort();
        // Exact catalog table set across migrations 001–008 (rusqlite_migration tracks its version
        // via PRAGMA user_version, adding no table). Asserting the explicit set — not a loose count —
        // so a dropped/renamed/forgotten table in a future migration fails the test.
        let mut expected = vec![
            "analysis_results",
            "app_meta",
            "collection_images",
            "collections",
            "decode_failure",
            "develop_snapshots",
            "edits",
            "face",
            "face_embedding",
            "face_rejection",
            "folders",
            "hdr_sources",
            "image_captions",
            "image_detections",
            "image_embedding",
            "image_features",
            "image_keywords",
            "image_pairs",
            "image_presence",
            "image_similarity_features",
            "image_stage_attempt",
            "image_suggestion",
            "image_user_labels",
            "images",
            "import_sessions",
            "keywords",
            "pano_detect_groups",
            "pano_detect_members",
            "pano_detect_scan",
            "panorama_sources",
            "person",
            "presets",
            "ratings_flags",
            "sidecar_outbox",
            "suggestion_model",
            "user_events",
        ];
        expected.sort();
        assert_eq!(names, expected, "catalog table set drifted from migrations");
    }

    #[test]
    fn refuses_newer_schema() {
        let path =
            std::env::temp_dir().join(format!("darkroom_schema_guard_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // Create + migrate to latest normally.
        Db::open(&path).unwrap();
        // Simulate a catalog written by a newer build (user_version beyond what we support).
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA user_version = {};",
                LATEST_SCHEMA_VERSION + 1
            ))
            .unwrap();
        }
        assert!(
            matches!(Db::open(&path), Err(DbError::SchemaTooNew { .. })),
            "must refuse a catalog from a newer build"
        );
        for ext in ["db", "db-wal", "db-shm"] {
            let _ = std::fs::remove_file(path.with_extension(ext));
        }
    }

    #[test]
    fn foreign_keys_enforced() {
        let db = Db::open_in_memory().unwrap();
        // edits.image_id references images(id); inserting an orphan must fail.
        let r = db.conn.execute(
            "INSERT INTO edits(image_id, process_version, params, updated_at) VALUES (999, 1, '{}', 0)",
            [],
        );
        assert!(r.is_err(), "FK violation should be rejected");
    }
}

//! Integrity regressions with disposable photographs and in-memory catalogs.
use core_db::{rusqlite::params, Db};
use core_import::{import, ImportMode, Pairing, RunToEnd};
use core_library::{edits, sidecar, ThumbCache};
use std::sync::Mutex;
use std::{fs, path::Path};

fn catalog(dir: &Path) -> (Db, i64, String) {
    let path = dir.join("A.CR3");
    fs::write(&path, b"original").unwrap();
    let db = Db::open_in_memory().unwrap();
    let file = path.to_str().unwrap().to_string();
    let hash = core_raw::content_hash(b"original");
    db.conn
        .execute(
            "INSERT INTO images(content_hash,file_size,path,original_filename,status,imported_at)
         VALUES(?1,8,?2,'A.CR3','present',0)",
            params![&hash[..], file],
        )
        .unwrap();
    let id = db.conn.last_insert_rowid();
    (db, id, file)
}

fn reject_foreign_sidecar(wrong_hash: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, path) = catalog(dir.path());
    let hash = core_raw::hex(&core_raw::content_hash(if wrong_hash {
        b"replaced"
    } else {
        b"original"
    }));
    let version = if wrong_hash { 1 } else { 999 };
    let json = format!(
        r#"{{"schemaVersion":{version},"contentHash":"{hash}","processVersion":6,
        "develop":{{"exposure":1.5}},"updatedAt":1,"rating":{{"stars":5,"flag":"pick"}},"keywords":["test"]}}"#
    );
    fs::write(sidecar::sidecar_path(&path), json).unwrap();
    let applied = sidecar::hydrate_if_blank(&db.conn, id, &path);
    let row = core_library::image_by_id(&db.conn, id).unwrap().unwrap();
    let edit = edits::get_edit(&db.conn, id).unwrap();
    assert!(
        row.stars == 0 && edit.is_none(),
        "foreign metadata applied: {applied:?}, stars={}, edit={edit:?}",
        row.stars
    );
}

#[test]
fn different_hash_is_rejected() {
    reject_foreign_sidecar(true)
}
#[test]
fn unknown_sidecar_schema_is_rejected() {
    reject_foreign_sidecar(false)
}

#[test]
fn malformed_catalog_edit_preserves_recoverable_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, path) = catalog(dir.path());
    edits::set_edit(&db.conn, id, 6, r#"{"exposure":1.5}"#, 123).unwrap();
    sidecar::write_sidecar(&db.conn, id).unwrap();
    let before = sidecar::read_sidecar(&path).unwrap().develop.unwrap();
    edits::set_edit(&db.conn, id, 6, "{broken", 124).unwrap();
    core_library::set_rating(&db.conn, id, 3).unwrap();
    let _ = sidecar::write_sidecar(&db.conn, id);
    let after = sidecar::read_sidecar(&path).unwrap().develop;
    assert_eq!(after, Some(before), "sidecar lost its last good edit");
}

#[test]
fn invalid_nested_metadata_or_a_late_keyword_failure_never_partially_apply() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, path) = catalog(dir.path());
    let mut sc = sidecar::gather(&db.conn, id).unwrap().unwrap();
    // Build the payload through the actual sidecar serializer.
    edits::set_edit(&db.conn, id, 6, r#"{"exposure":1.5}"#, 123).unwrap();
    sc.develop = sidecar::gather(&db.conn, id).unwrap().unwrap().develop;
    db.conn.execute("DELETE FROM edits", []).unwrap();
    sc.process_version = Some(6);
    sc.rating.stars = 5;
    sc.keywords = vec!["one".into(), "two".into()];
    let unchanged = || {
        let row = core_library::image_by_id(&db.conn, id).unwrap().unwrap();
        assert_eq!(row.stars, 0);
        assert!(edits::get_edit(&db.conn, id).unwrap().is_none());
        assert!(core_library::keywords::keywords_for_image(&db.conn, id)
            .unwrap()
            .is_empty());
    };
    for bad in ["hash", "version", "color"] {
        let mut invalid = sc.clone();
        match bad {
            "hash" => invalid.content_hash = "malformed".into(),
            "version" => invalid.process_version = Some(999),
            _ => invalid.rating.color_label = Some("unknown".into()),
        }
        assert!(sidecar::apply(&db.conn, id, &invalid).is_err());
        unchanged();
    }
    db.conn.execute_batch("CREATE TRIGGER fail_second BEFORE INSERT ON keywords WHEN NEW.name='two' BEGIN SELECT RAISE(ABORT,'forced failure'); END; BEGIN;").unwrap();
    assert!(sidecar::apply(&db.conn, id, &sc).is_err());
    unchanged();
    db.conn
        .execute_batch("COMMIT; DROP TRIGGER fail_second;")
        .unwrap();
    let renamed = dir.path().join("renamed.CR3");
    fs::rename(path, &renamed).unwrap();
    db.conn
        .execute("UPDATE images SET path=?1", [renamed.to_str().unwrap()])
        .unwrap();
    sidecar::apply(&db.conn, id, &sc).unwrap();
    assert_eq!(
        core_library::image_by_id(&db.conn, id)
            .unwrap()
            .unwrap()
            .stars,
        5
    );
}
#[test]
fn new_file_at_old_path_is_not_the_missing_original() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, path) = catalog(dir.path());
    edits::set_edit(&db.conn, id, 6, r#"{"exposure":1.5}"#, 123).unwrap();
    let original = core_library::image_by_id(&db.conn, id)
        .unwrap()
        .unwrap()
        .content_hash;
    fs::write(&path, b"replaced").unwrap();
    assert_eq!(core_library::reconcile(&db.conn).unwrap().now_missing, 1);
    let next = dir.path().join("replacement");
    fs::write(&next, b"new file").unwrap();
    fs::rename(&next, &path).unwrap();
    assert_eq!(core_library::reconcile(&db.conn).unwrap().restored, 0);
    fs::write(&path, b"original").unwrap();
    assert_eq!(core_library::reconcile(&db.conn).unwrap().restored, 1);
    assert_eq!(core_library::reconcile(&db.conn).unwrap().restored, 0);
    assert_eq!(
        core_library::image_by_id(&db.conn, id)
            .unwrap()
            .unwrap()
            .content_hash,
        original
    );
    assert!(edits::get_edit(&db.conn, id).unwrap().is_some());
}

fn import_fixture(preexisting_copy: bool) {
    let root = tempfile::tempdir().unwrap();
    let card = root.path().join("card");
    let lib = root.path().join("lib");
    let subdir = lib.join("2026/2026-06-06");
    fs::create_dir_all(&card).unwrap();
    fs::create_dir_all(&subdir).unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library/2026/2026-06-06/_55A3947.CR3");
    let cardfile = card.join("test.CR3");
    let dest = subdir.join("test.CR3");
    fs::copy(fixture, &cardfile).unwrap();
    if preexisting_copy {
        fs::copy(&cardfile, &dest).unwrap();
    } else {
        fs::write(subdir.join("test.CR3.part"), b"other operation").unwrap();
    }
    let thumbs = ThumbCache::new(&root.path().join("thumbs")).unwrap();
    let db = Mutex::new(Db::open_in_memory().unwrap());
    let stats = import(
        &db,
        &thumbs,
        &card,
        ImportMode::Copy,
        &lib,
        true,
        Pairing::Standalone,
        |_, _, _| {},
        &RunToEnd,
    )
    .unwrap();
    assert!(dest.exists(), "check fixture capture date");
    let n: i64 = db
        .lock()
        .unwrap()
        .conn
        .query_row("SELECT count(*) FROM images", [], |row| row.get(0))
        .unwrap();
    if preexisting_copy {
        assert_eq!(
            n, 1,
            "identical destination remained uncatalogued: {stats:?}"
        );
    } else {
        assert_eq!(n, 1, "import did not complete");
        assert_eq!(
            fs::read(subdir.join("test.CR3.part")).ok(),
            Some(b"other operation".to_vec()),
            "import consumed a staging file it did not create"
        );
    }
}
#[test]
fn import_leaves_unowned_staging_file_alone() {
    import_fixture(false)
}

#[test]
fn no_exif_date_routes_and_indexes_by_original_mtime() {
    for mode in [ImportMode::Copy, ImportMode::Reference] {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("card");
        fs::create_dir(&card).unwrap();
        let src = card.join("no-exif.png");
        fs::write(&src, include_bytes!("../../../src-tauri/icons/128x128.png")).unwrap();
        let timestamp = 1_704_067_200;
        fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(timestamp))
            .unwrap();
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let thumbs = ThumbCache::new(&tmp.path().join("cache")).unwrap();
        let root = tmp.path().join("photos");
        let stats = import(
            &db,
            &thumbs,
            &card,
            mode,
            &root,
            true,
            Pairing::Standalone,
            |_, _, _| {},
            &RunToEnd,
        )
        .unwrap();
        assert_eq!(stats.added, 1, "{stats:?}");
        let db = db.lock().unwrap();
        let image = core_library::image_by_id(&db.conn, 1).unwrap().unwrap();
        assert_eq!(image.capture_date, Some(timestamp as i64));
        assert_eq!(core_library::date_tree(&db.conn).unwrap()[0].year, "2024");
        if matches!(mode, ImportMode::Copy) {
            assert_eq!(
                Path::new(&image.path),
                root.join("2024/2024-01-01/no-exif.png")
            );
        }
    }
}

#[test]
fn retry_adopts_verified_uncatalogued_copy() {
    import_fixture(true)
}

#[test]
fn interrupted_metadata_is_retryable_across_restart() {
    use core_import::{import_files_with_options, ImportOptions};
    let root = tempfile::tempdir().unwrap();
    let card = root.path().join("card");
    let lib = root.path().join("lib");
    let catalog = root.path().join("test.db");
    fs::create_dir(&card).unwrap();
    let src = card.join("photo.png");
    let bytes = include_bytes!("../../../src-tauri/icons/128x128.png");
    fs::write(&src, bytes).unwrap();
    let hash = core_raw::hex(&core_raw::content_hash(bytes));
    let side = card.join("photo.png.json");
    let json = format!(
        r#"{{"schemaVersion":1,"contentHash":"{hash}","processVersion":6,
        "develop":{{"exposure":1.5}},"updatedAt":1,"rating":{{"stars":5,"flag":"pick"}},"keywords":["test"]}}"#
    );
    let thumbs = ThumbCache::new(&root.path().join("thumbs")).unwrap();
    let run = |mode| {
        let db = Mutex::new(Db::open(&catalog).unwrap());
        import_files_with_options(
            &db,
            &thumbs,
            &card,
            std::slice::from_ref(&src),
            mode,
            &lib,
            Pairing::Standalone,
            None,
            &ImportOptions {
                rating: Some(4),
                keywords: vec!["camera".into()],
                new_collection: Some("Trip".into()),
                ..Default::default()
            },
            |_, _, _| {},
            &RunToEnd,
        )
        .unwrap()
    };
    fs::write(&side, json.replace(&hash, &"aa".repeat(32))).unwrap();
    assert_eq!(run(ImportMode::Move).failed, 1);
    assert!(src.exists() && side.exists());
    fs::write(&side, &json).unwrap();
    for table in ["keywords", "collection_images"] {
        let db = Db::open(&catalog).unwrap();
        db.conn.execute_batch(&format!("CREATE TRIGGER injection BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT,'forced'); END;")).unwrap();
        drop(db);
        let stats = run(ImportMode::Copy);
        assert_eq!((stats.failed, stats.added), (1, 0), "{stats:?}");
        assert!(stats.failures[0].contains("forced"), "{stats:?}");
        let db = Db::open(&catalog).unwrap();
        db.conn.execute_batch("DROP TRIGGER injection").unwrap();
        for table in [
            "images",
            "keywords",
            "collections",
            "edits",
            "sidecar_outbox",
        ] {
            assert_eq!(
                db.conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        let photos = core_library::enumerate_raws(&lib, true);
        assert_eq!(photos.len(), 1);
        assert_eq!(fs::read(&photos[0]).unwrap(), bytes);
        assert_eq!(
            fs::read_to_string(sidecar::sidecar_path(photos[0].to_str().unwrap())).unwrap(),
            json
        );
    }
    let retry = run(ImportMode::Move);
    assert_eq!((retry.added, retry.source_retained), (1, 1), "{retry:?}");
    assert!(src.exists() && side.exists());
    assert_eq!(run(ImportMode::Copy).skipped, 1);
    let db = Db::open(&catalog).unwrap();
    let row = core_library::image_by_id(&db.conn, 1).unwrap().unwrap();
    assert_eq!((row.stars, row.flag.as_str()), (4, "pick"));
    assert!(edits::get_edit(&db.conn, 1).unwrap().is_some());
    assert_eq!(
        core_library::keywords::keywords_for_image(&db.conn, 1)
            .unwrap()
            .len(),
        2
    );
    for table in ["images", "collection_images", "sidecar_outbox"] {
        assert_eq!(
            db.conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}

#[test]
fn retry_recovers_suffixed_photo_and_rejects_ambiguous_destinations() {
    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card");
    let lib = dir.path().join("library");
    let dest = lib.join("2024/2024-01-01");
    fs::create_dir_all(&dest).unwrap();
    fs::create_dir(&card).unwrap();
    let src = card.join("a.png");
    let bytes = include_bytes!("../../../src-tauri/icons/128x128.png");
    fs::write(&src, bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(&src)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1704067200))
        .unwrap();
    fs::write(dest.join("a.png"), b"unrelated").unwrap();
    fs::write(dest.join("a_1.png"), bytes).unwrap();
    fs::write(dest.join("a_2.png"), bytes).unwrap();
    let db = Mutex::new(Db::open_in_memory().unwrap());
    let cache = ThumbCache::new(&dir.path().join("cache")).unwrap();
    let run = || {
        import(
            &db,
            &cache,
            &card,
            ImportMode::Copy,
            &lib,
            true,
            Pairing::Standalone,
            |_, _, _| {},
            &RunToEnd,
        )
        .unwrap()
    };
    assert_eq!(run().failed, 1);
    fs::rename(dest.join("a_2.png"), dir.path().join("outside.png")).unwrap();
    assert_eq!(run().added, 1);
    assert_eq!(run().skipped, 1);
    assert_eq!(fs::read(dest.join("a.png")).unwrap(), b"unrelated");
    assert!(!dest.join("a_2.png").exists());
    let db = db.lock().unwrap();
    assert_eq!(
        Path::new(
            &core_library::image_by_id(&db.conn, 1)
                .unwrap()
                .unwrap()
                .path
        ),
        dest.join("a_1.png")
    );
}

use core_library::trash;
use std::cell::Cell;
#[test]
fn replacement_is_never_offered_to_trash() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, path) = catalog(dir.path());
    let targets = trash::plan_trash(&db.conn, &[id]).unwrap();
    fs::write(&path, b"replaced").unwrap(); // same length, different bytes
    let calls = Cell::new(0);
    let (_gone, _) = trash::trash_files(&targets, &|_| {
        calls.set(calls.get() + 1);
        false
    });
    assert_eq!(
        calls.get(),
        0,
        "the remover was called for a different file"
    );
}

#[test]
fn absent_original_does_not_destroy_last_edit_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, path) = catalog(dir.path());
    edits::set_edit(&db.conn, id, 6, r#"{"exposure":1.5}"#, 123).unwrap();
    fs::rename(&path, dir.path().join("moved.CR3")).unwrap();
    let result = trash::trash_images_with(&db.conn, &[id], &|_| false).unwrap();
    assert!(
        edits::get_edit(&db.conn, id).unwrap().is_some(),
        "lost edit even though nothing was sent to Trash, reported {} trashed",
        result.trashed
    );
}

#[test]
fn trash_requires_confirmed_removal_and_matching_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, path) = catalog(dir.path());
    edits::set_edit(&db.conn, id, 6, r#"{"exposure":1.5}"#, 123).unwrap();
    let json = sidecar::sidecar_path(&path);
    fs::write(&json, b"{}").unwrap();
    let result =
        trash::trash_images_with(&db.conn, &[id], &|_| panic!("ambiguous metadata")).unwrap();
    assert_eq!(result.failed, 1);
    assert_eq!(fs::read(&json).unwrap(), b"{}");
    fs::rename(&json, dir.path().join("unrelated")).unwrap();
    sidecar::write_sidecar(&db.conn, id).unwrap();
    let result = trash::trash_images_with(&db.conn, &[id], &|_| true).unwrap();
    assert_eq!(result.failed, 1);
    assert!(json.exists());
    let result = trash::trash_images_with(&db.conn, &[id], &|p| {
        assert_eq!(p, Path::new(&path));
        fs::rename(p, dir.path().join("simulated-trash")).unwrap();
        fs::write(&json, b"changed").unwrap();
        true
    })
    .unwrap();
    assert_eq!(result.failed, 1);
    assert!(result.errors[0].contains("Restore"));
    assert_eq!(fs::read(json).unwrap(), b"changed");
    assert!(edits::get_edit(&db.conn, id).unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn swapped_symlink_and_duplicate_hard_link_are_never_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, path) = catalog(dir.path());
    let original = dir.path().join("new.cr3");
    let targets = trash::plan_trash(&db.conn, &[id]).unwrap();
    fs::rename(&path, &original).unwrap();
    std::os::unix::fs::symlink(&original, &path).unwrap();
    assert_eq!(trash::trash_files(&targets, &|_| panic!("link")).1, 1);
    fs::rename(&path, dir.path().join("link")).unwrap();
    fs::hard_link(&original, &path).unwrap();
    assert_eq!(trash::trash_files(&targets, &|_| panic!("hardlink")).1, 1);
}

#[test]
fn changed_catalog_entry_blocks_trash_even_when_file_matches() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, _) = catalog(dir.path());
    let targets = trash::plan_trash(&db.conn, &[id]).unwrap();
    db.conn
        .execute("UPDATE images SET path='elsewhere'", [])
        .unwrap();
    let (gone, errors) =
        trash::trash_checked(&targets, &|t| t.current(&db.conn), &|_| panic!("stale"));
    assert!(gone.is_empty());
    assert_eq!(errors.len(), 1);
}

#[test]
fn move_only_trashes_a_durable_unchanged_copy_and_never_replays_removal() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    struct Probe<'a> {
        db: &'a Mutex<Db>,
        dir: &'a Path,
        scenario: &'static str,
        stopped: AtomicBool,
        removals: AtomicUsize,
    }
    impl core_import::ImportControl for Probe<'_> {
        fn should_stop(&self) -> bool {
            self.stopped.load(Ordering::SeqCst)
        }
        fn committed(&self) {
            if self.scenario == "stop" {
                self.stopped.store(true, Ordering::SeqCst);
            }
        }
        fn sync_move_storage(&self, path: &Path) -> std::io::Result<()> {
            let is_db = path.ends_with("test.db");
            if (self.scenario == "sync" && !is_db) || (self.scenario == "catalog" && is_db) {
                return Err(std::io::Error::from(std::io::ErrorKind::StorageFull));
            }
            if self.scenario == "eject" && !is_db {
                fs::rename(path, self.dir.join("ejected"))?;
            }
            Ok(())
        }
        fn trash_source(&self, path: &Path) -> bool {
            assert!(
                matches!(self.scenario, "ok" | "trash" | "pair"),
                "unsafe removal in {}",
                self.scenario
            );
            let db = self
                .db
                .try_lock()
                .expect("removal must run outside DB lock");
            let dest:String=db.conn.query_row("SELECT path FROM images JOIN import_sessions ON import_sessions.id=images.import_session_id WHERE finished_at IS NOT NULL",[],|r|r.get(0)).unwrap();
            assert!(Path::new(&dest).is_file());
            self.removals.fetch_add(1, Ordering::SeqCst);
            self.scenario != "trash"
                && fs::rename(path, self.dir.join(path.file_name().unwrap())).is_ok()
        }
    }

    for scenario in [
        "ok",
        "pair",
        "trash",
        "source",
        "stop",
        "sync",
        "catalog",
        "eject",
        "db_failure",
        "replace_same_bytes",
        "copy",
        "reference",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let card = dir.path().join("card");
        let lib = dir.path().join("lib");
        fs::create_dir(&card).unwrap();
        let src = card.join("test.png");
        let bytes = include_bytes!("../../../src-tauri/icons/128x128.png");
        fs::write(&src, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1704067200))
            .unwrap();
        let hash = core_raw::hex(&core_raw::content_hash(bytes));
        if scenario == "pair" {
            fs::write(card.join("test.png.json"),format!(r#"{{"schemaVersion":1,"contentHash":"{hash}","rating":{{"stars":4,"flag":"pick"}},"keywords":[],"updatedAt":1}}"#)).unwrap();
        }
        let cache = ThumbCache::new(&dir.path().join("cache")).unwrap();
        let path = dir.path().join("test.db");
        let mode = match scenario {
            "copy" => ImportMode::Copy,
            "reference" => ImportMode::Reference,
            _ => ImportMode::Move,
        };
        {
            let db = Mutex::new(Db::open(&path).unwrap());
            if scenario == "db_failure" {
                db.lock().unwrap().conn.execute_batch("CREATE TRIGGER fail_session BEFORE UPDATE ON import_sessions BEGIN SELECT RAISE(ABORT,'disk error'); END;").unwrap();
            }
            let probe = Probe {
                db: &db,
                dir: dir.path(),
                scenario,
                stopped: AtomicBool::new(false),
                removals: AtomicUsize::new(0),
            };
            let result = import(
                &db,
                &cache,
                &card,
                mode,
                &lib,
                true,
                Pairing::Standalone,
                |_, _, row| {
                    if row.is_some() && matches!(scenario, "source" | "replace_same_bytes") {
                        fs::rename(&src, dir.path().join("original")).unwrap();
                        if scenario == "source" {
                            fs::write(&src, b"replacement").unwrap();
                        } else {
                            fs::write(&src, bytes).unwrap();
                        }
                    }
                },
                &probe,
            );
            assert_eq!(
                db.lock()
                    .unwrap()
                    .conn
                    .query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                1
            );
            let calls = probe.removals.load(Ordering::SeqCst);
            if scenario == "db_failure" {
                assert!(result.is_err());
                assert!(src.exists());
                assert_eq!(calls, 0);
                continue;
            }
            let stats = result.unwrap();
            assert_eq!(stats.added, 1, "{scenario} {stats:?}");
            let trashed = matches!(scenario, "ok" | "pair");
            assert_eq!(
                calls,
                match scenario {
                    "ok" | "trash" => 1,
                    "pair" => 2,
                    _ => 0,
                },
                "{scenario} {stats:?}"
            );
            assert_eq!(src.exists(), !trashed, "{scenario}");
            assert_eq!(
                stats.source_retained,
                usize::from(!trashed && matches!(mode, ImportMode::Move)),
                "{scenario}"
            );
            if scenario == "source" {
                assert_eq!(fs::read(&src).unwrap(), b"replacement");
            }
            if scenario == "pair" {
                assert!(dir.path().join("test.png.json").exists());
            }
        }
        let db = Mutex::new(Db::open(&path).unwrap());
        let image = core_library::image_by_id(&db.lock().unwrap().conn, 1)
            .unwrap()
            .unwrap();
        if scenario != "reference" {
            assert_eq!(Path::new(&image.path), lib.join("2024/2024-01-01/test.png"));
        }
        if scenario != "eject" {
            core_raw::verify_file(Path::new(&image.path), &hash).unwrap();
        }
        if scenario == "trash" {
            let probe = Probe {
                db: &db,
                dir: dir.path(),
                scenario: "never",
                stopped: AtomicBool::new(false),
                removals: AtomicUsize::new(0),
            };
            let again = import(
                &db,
                &cache,
                &card,
                ImportMode::Move,
                &lib,
                true,
                Pairing::Standalone,
                |_, _, _| {},
                &probe,
            )
            .unwrap();
            assert_eq!(again.skipped, 1);
            assert!(src.exists());
        }
    }
}

#[test]
fn process_exit_after_catalog_commit_leaves_both_copies_and_retry_skips() {
    const CHILD: &str = "DARKROOM_MOVE_CRASH_CHILD";
    if let Some(dir) = std::env::var_os(CHILD) {
        let dir = Path::new(&dir);
        let db = Mutex::new(Db::open(&dir.join("catalog.db")).unwrap());
        let cache = ThumbCache::new(&dir.join("cache")).unwrap();
        struct BeforeRemoval;
        impl core_import::ImportControl for BeforeRemoval {
            fn should_stop(&self) -> bool {
                false
            }
            fn trash_source(&self, _: &Path) -> bool {
                panic!("child passed simulated crash")
            }
        }
        let _ = import(
            &db,
            &cache,
            &dir.join("card"),
            ImportMode::Move,
            &dir.join("lib"),
            true,
            Pairing::Standalone,
            |_, _, row| {
                if row.is_some() {
                    std::process::exit(63)
                }
            },
            &BeforeRemoval,
        );
        panic!("child never committed");
    }
    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card");
    fs::create_dir(&card).unwrap();
    let bytes = include_bytes!("../../../src-tauri/icons/128x128.png");
    fs::write(card.join("shot.png"), bytes).unwrap();
    let code = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "process_exit_after_catalog_commit_leaves_both_copies_and_retry_skips",
        ])
        .env(CHILD, dir.path())
        .status()
        .unwrap();
    assert_eq!(code.code(), Some(63));
    let db = Mutex::new(Db::open(&dir.path().join("catalog.db")).unwrap());
    let image = core_library::image_by_id(&db.lock().unwrap().conn, 1)
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(image.path).unwrap(), bytes);
    let cache = ThumbCache::new(&dir.path().join("cache")).unwrap();
    let stats = import(
        &db,
        &cache,
        &card,
        ImportMode::Copy,
        &dir.path().join("lib"),
        true,
        Pairing::Standalone,
        |_, _, _| {},
        &RunToEnd,
    )
    .unwrap();
    assert_eq!((stats.skipped, stats.added), (1, 0));
    assert_eq!(fs::read(card.join("shot.png")).unwrap(), bytes);
}

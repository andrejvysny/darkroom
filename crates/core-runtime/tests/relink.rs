use core_db::{rusqlite::params, Db};
use core_model::identity::ImageId;
use core_runtime::{
    publication::{PublicationGate, SourceKey},
    relink::recover,
};
use std::sync::Mutex;

#[test]
fn cross_root_rename_is_unique_and_keeps_identity_and_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let first = root.join("first");
    let last = root.join("last");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&last).unwrap();
    let db = Db::open_in_memory().unwrap();
    let src = first.join("shot.CR3");
    let dest = last.join("changed-name.CR3");
    let duplicate = first.join("other.CR3");
    std::fs::write(&src, b"original").unwrap();
    let digest = core_raw::content_hash(b"original");
    let hash = core_raw::hex(&digest);
    let a = core_library::add_root(&db.conn, &first).unwrap();
    let b = core_library::add_root(&db.conn, &last).unwrap();
    db.conn.execute("INSERT INTO images(id,path,original_filename,folder_id,file_size,status,imported_at,content_hash) VALUES(7,?1,'shot.CR3',?2,8,'present',0,?3),(8,'companion.jpg','companion.jpg',NULL,3,'present',0,X'01')",params![src.to_str().unwrap(),a,&digest[..]]).unwrap();
    core_library::save_edit_with_intent(&db.conn, 7, 6, r#"{"exposure":1.5}"#, 123).unwrap();
    core_library::set_rating(&db.conn, 7, 5).unwrap();
    core_library::keywords::add_keyword_to_image(&db.conn, 7, "night").unwrap();
    let album = core_library::create_collection(&db.conn, "Stars", false, None).unwrap();
    core_library::add_images_to_collection(&db.conn, album, &[7]).unwrap();
    core_library::link_pair(&db.conn, 7, 8).unwrap();
    let db = Mutex::new(db);
    let gate = PublicationGate::default();
    let token = gate
        .capture(
            ImageId(7),
            SourceKey {
                path: src.display().to_string(),
                hash: hash.clone(),
            },
        )
        .unwrap();
    std::fs::copy(&src, &duplicate).unwrap();
    assert_eq!(recover(&db, &gate, &|| false).unwrap(), 0);
    std::fs::rename(&src, &dest).unwrap();
    assert_eq!(recover(&db, &gate, &|| false).unwrap(), 0);
    std::fs::rename(&duplicate, tmp.path().join("elsewhere")).unwrap();
    let plan = core_library::relink::Snapshot::capture(&db.lock().unwrap().conn)
        .unwrap()
        .discover(&|| false)
        .unwrap();
    std::fs::write(&dest, b"replaced").unwrap();
    assert!(plan.apply(&db.lock().unwrap().conn).unwrap().is_empty());
    assert_eq!(recover(&db, &gate, &|| false).unwrap(), 0);
    std::fs::write(&dest, b"original").unwrap();
    core_library::reconcile(&db.lock().unwrap().conn).unwrap();
    assert_eq!(recover(&db, &gate, &|| true).unwrap(), 0);
    let adjacent = core_library::sidecar::sidecar_path(dest.to_str().unwrap());
    let mut snapshot = core_library::sidecar::gather(&db.lock().unwrap().conn, 7)
        .unwrap()
        .unwrap();
    let conflict = {
        let mut other = snapshot.clone();
        other.rating.stars = 2;
        serde_json::to_vec(&other).unwrap()
    };
    std::fs::write(&adjacent, &conflict).unwrap();
    assert_eq!(recover(&db, &gate, &|| false).unwrap(), 0);
    assert_eq!(std::fs::read(&adjacent).unwrap(), conflict);
    snapshot.updated_at -= 1;
    std::fs::write(&adjacent, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    assert_eq!(recover(&db, &gate, &|| false).unwrap(), 1);
    assert!(gate.with_current(&token, || ()).is_err());
    assert_eq!(recover(&db, &gate, &|| false).unwrap(), 0);
    let db = db.lock().unwrap();
    let row = core_library::image_by_id(&db.conn, 7).unwrap().unwrap();
    assert_eq!(row.path, dest.display().to_string());
    assert_eq!(row.stars, 5);
    assert_eq!(row.content_hash, hash);
    assert!(core_library::edits::get_edit(&db.conn, 7)
        .unwrap()
        .is_some());
    assert_eq!(
        core_library::pairs::secondaries_of(&db.conn, 7).unwrap(),
        [8]
    );
    assert_eq!(
        core_library::keywords::keywords_for_image(&db.conn, 7)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.conn
            .query_row(
                "SELECT COUNT(*) FROM collection_images WHERE image_id=7",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    assert_eq!(
        db.conn
            .query_row(
                "SELECT folder_id FROM images WHERE id=7 AND status='present'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        b
    );
    assert_eq!(
        db.conn
            .query_row(
                "SELECT path FROM sidecar_outbox WHERE image_id=7",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        row.path
    );
}

#[test]
fn explicit_choice_resolves_duplicates_only_for_the_reviewed_missing_original() {
    use core_runtime::relink::{choose, Choice};
    let temp = tempfile::tempdir().unwrap();
    let top = temp.path().canonicalize().unwrap();
    let root = top.join("watched");
    std::fs::create_dir(&root).unwrap();
    let original = root.join("old.CR3");
    let left = root.join("left.CR3");
    let right = root.join("right.CR3");
    let wrong = root.join("wrong.CR3");
    let outside = top.join("outside.CR3");
    let db = Db::open_in_memory().unwrap();
    let folder = core_library::add_root(&db.conn, &root).unwrap();
    let digest = core_raw::content_hash(b"original");
    let source = SourceKey {
        path: original.display().to_string(),
        hash: core_raw::hex(&digest),
    };
    db.conn.execute("INSERT INTO images(id,path,original_filename,folder_id,file_size,status,imported_at,content_hash) VALUES(7,?1,'old.CR3',?2,8,'missing',0,?3)",params![source.path,folder,&digest[..]]).unwrap();
    core_library::save_edit_with_intent(&db.conn, 7, 6, r#"{"exposure":1.5}"#, 123).unwrap();
    for path in [&left, &right, &outside] {
        std::fs::write(path, b"original").unwrap();
    }
    std::fs::write(&wrong, b"replaced").unwrap();
    let db = Mutex::new(db);
    let gate = PublicationGate::default();
    let token = gate.capture(ImageId(7), source.clone()).unwrap();
    assert_eq!(recover(&db, &gate, &|| false).unwrap(), 0);
    let pick = |path: &std::path::Path, original: SourceKey| {
        choose(
            &db,
            &gate,
            &|| false,
            Choice {
                id: 7,
                source: original,
                selected: path.to_owned(),
            },
        )
    };
    assert!(pick(&wrong, source.clone()).is_err());
    assert!(pick(&outside, source.clone()).is_err());
    assert!(pick(
        &right,
        SourceKey {
            hash: "bad".into(),
            ..source.clone()
        }
    )
    .is_err());
    std::fs::write(&original, b"newcomer").unwrap();
    assert!(pick(&right, source.clone()).is_err());
    std::fs::rename(&original, top.join("kept")).unwrap();
    let adjacent = core_library::sidecar::sidecar_path(left.to_str().unwrap());
    std::fs::write(&adjacent, b"future").unwrap();
    assert!(pick(&left, source.clone()).is_err());
    assert!(gate.with_current(&token, || ()).is_ok());
    pick(&right, source.clone()).unwrap();
    assert!(gate.with_current(&token, || ()).is_err());
    assert!(pick(&left, source).is_err());
    let db = db.lock().unwrap();
    let row = core_library::image_by_id(&db.conn, 7).unwrap().unwrap();
    assert_eq!(row.path, right.display().to_string());
    assert_eq!(
        core_library::edits::get_edit(&db.conn, 7).unwrap().unwrap(),
        r#"{"exposure":1.5}"#
    );
    assert_eq!(std::fs::read(adjacent).unwrap(), b"future");
    for path in [&left, &right, &outside] {
        assert_eq!(std::fs::read(path).unwrap(), b"original");
    }
}

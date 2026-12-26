//! Manual sidecar actions share the background writer's publication gate.
//! Never hash an entire library while holding the SQLite mutex.
use super::{production_write, write_one, SidecarOutcome};
use crate::publication::PublicationGate;
use core_db::Db;
use core_library::{sidecar, trash};
use std::path::Path;
use std::sync::Mutex;

const CHANGED: &str = "Catalog or media changed. Retry the sidecar operation.";

fn targets(db: &Mutex<Db>) -> Result<Vec<i64>, String> {
    let db = db.lock().map_err(|_| CHANGED)?;
    let mut stmt = db
        .conn
        .prepare("SELECT id FROM images WHERE status='present' ORDER BY id")
        .map_err(|e| e.to_string())?;
    let ids = stmt
        .query_map([], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    ids.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub fn write(gate: &PublicationGate, db: &Mutex<Db>) -> Result<usize, String> {
    let epoch = gate.epoch();
    let mut written = 0;
    for id in targets(db)? {
        if gate.epoch() != epoch {
            return Err(CHANGED.into());
        }
        match write_one(gate, db, id, &production_write, &|| {})? {
            SidecarOutcome::Written => written += 1,
            SidecarOutcome::Failed(error) => {
                return Err(format!(
                    "Wrote {written} sidecars. Photo #{id} failed. {}",
                    super::safe_write_error(&error)
                ))
            }
            _ => {
                return Err(format!(
                    "Wrote {written} sidecars. Photo #{id} changed or is unavailable."
                ))
            }
        }
    }
    Ok(written)
}

pub fn rebuild(gate: &PublicationGate, db: &Mutex<Db>) -> Result<usize, String> {
    let epoch = gate.epoch();
    let mut restored = 0;
    for id in targets(db)? {
        let row = {
            let db = db.lock().map_err(|_| CHANGED)?;
            core_library::image_by_id(&db.conn, id)
                .map_err(|e| e.to_string())?
                .ok_or(CHANGED)?
        };
        let adjacent = sidecar::sidecar_path(&row.path);
        if trash::confirmed_absent(&adjacent) {
            continue;
        }
        let err = |e: core_library::LibError| {
            format!(
                "Restored {restored} photos. Photo #{id} failed. {}",
                super::safe_write_error(&e.to_string())
            )
        };
        let copy = trash::FileIdentity::capture(&adjacent).map_err(|_| CHANGED)?;
        let Some((sc, _)) = sidecar::verified_copy(&adjacent, &row.content_hash).map_err(err)?
        else {
            return Err(CHANGED.into());
        };
        let path = Path::new(&row.path);
        let source = trash::verified_identity(path, &row.content_hash).map_err(|_| CHANGED)?;
        let _guard = gate.commit_guard(epoch).map_err(|_| CHANGED)?;
        if !copy.matches(&adjacent) || !source.matches(path) {
            return Err(CHANGED.into());
        }
        let db = db.lock().map_err(|_| CHANGED)?;
        if sidecar::hydrate_snapshot(&db.conn, id, &row.path, &sc).map_err(err)? {
            restored += 1;
        }
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidecar::test_support::Fix;
    use std::fs;

    #[test]
    fn manual_mirror_and_rebuild_never_cross_replacements_or_overwrite_newer_work() {
        let f = Fix::new("bulk");
        let a = f.insert_image(7, "photo.cr3");
        let source = f.dir().join("photo.cr3");
        let file = f.dir().join("photo.cr3.json");
        core_library::set_edit(&f.db.lock().unwrap().conn, a, 6, r#"{"exposure":1.5}"#, 100)
            .unwrap();
        assert_eq!(write(&f.gate, &f.db).unwrap(), 1);
        let before = fs::read(&file).unwrap();
        core_library::set_edit(&f.db.lock().unwrap().conn, a, 6, r#"{"exposure":2.5}"#, 200)
            .unwrap();
        assert_eq!(rebuild(&f.gate, &f.db).unwrap(), 0);
        assert_eq!(
            core_library::get_edit(&f.db.lock().unwrap().conn, a)
                .unwrap()
                .as_deref(),
            Some(r#"{"exposure":2.5}"#)
        );
        fs::write(&source, [8u8; 64]).unwrap();
        assert!(write(&f.gate, &f.db).is_err());
        assert!(rebuild(&f.gate, &f.db).is_err());
        assert_eq!(fs::read(&file).unwrap(), before);
        fs::write(&source, [7u8; 64]).unwrap();
        f.db.lock()
            .unwrap()
            .conn
            .execute("DELETE FROM edits", [])
            .unwrap();
        assert!(write(&f.gate, &f.db).is_err());
        assert_eq!(fs::read(&file).unwrap(), before);
        assert_eq!(rebuild(&f.gate, &f.db).unwrap(), 1);
        assert_eq!(
            core_library::get_edit(&f.db.lock().unwrap().conn, a)
                .unwrap()
                .as_deref(),
            Some(r#"{"exposure":1.5}"#)
        );
    }
}

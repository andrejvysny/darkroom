//! Recover a rename only from a complete, unambiguous scan of watched roots.
//! Filesystem traversal and content hashing run outside the catalog lock.
use crate::{error::LibError, trash::FileIdentity};
use core_db::rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::path::Path;

struct Original {
    id: i64,
    path: String,
    hash: String,
    size: u64,
    status: String,
}

pub struct Snapshot {
    roots: Vec<(i64, String)>,
    rows: Vec<Original>,
}

struct Candidate {
    row: Original,
    new_path: String,
    folder: i64,
    root: String,
    identity: FileIdentity,
    sidecar: Option<(FileIdentity, crate::sidecar::Sidecar)>,
}

#[derive(Default)]
pub struct Plan {
    candidates: Vec<Candidate>,
    pub ambiguous: Vec<i64>,
}

fn absent(path: &str) -> bool {
    Path::new(path)
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

impl Snapshot {
    pub fn capture(conn: &Connection) -> Result<Self, LibError> {
        let roots = conn
            .prepare(
                "SELECT id,path FROM folders WHERE is_watched=1 ORDER BY length(path) DESC,id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let rows=conn.prepare("SELECT id,path,lower(hex(content_hash)),file_size,status FROM images WHERE folder_id IN (SELECT id FROM folders WHERE is_watched=1)")?
            .query_map([],|r|Ok(Original{id:r.get(0)?,path:r.get(1)?,hash:r.get(2)?,size:r.get::<_,i64>(3)? as u64,status:r.get(4)?}))?.collect::<Result<Vec<_>,_>>()?;
        Ok(Self { roots, rows })
    }

    /// The original may still be marked present if a rename arrived before
    /// the remove notification. A surviving copy is never a rename.
    pub fn discover(self, stop: &dyn Fn() -> bool) -> Result<Plan, LibError> {
        let mut candidates = HashMap::<String, Vec<(i64, String, String)>>::new();
        let mut sizes = HashSet::new();
        let mut known = HashSet::new();
        let mut missing = Vec::new();
        for row in self.rows {
            if stop() {
                return Ok(Plan::default());
            }
            known.insert(row.path.clone());
            if absent(&row.path) {
                sizes.insert(row.size);
                candidates.entry(row.hash.clone()).or_default();
                missing.push(row);
            }
        }
        let mut plan = Plan::default();
        if missing.is_empty() {
            return Ok(plan);
        }
        // Scan across roots together. With an unavailable subtree a second
        // copy could be hidden there, so defer automatic recovery.
        for (folder, root) in self.roots {
            for entry in walkdir::WalkDir::new(&root).follow_links(false) {
                if stop() {
                    return Ok(Plan::default());
                }
                let entry = entry.map_err(|e| LibError::Other(e.to_string()))?;
                let path = entry.path();
                if !entry.file_type().is_file() || !crate::index::is_supported(path) {
                    continue;
                }
                let Some(name) = path.to_str() else { continue };
                if !known.insert(name.to_owned()) || !sizes.contains(&path.metadata()?.len()) {
                    continue;
                }
                let (hash, _) = core_raw::hash_file(path)?;
                if let Some(matches) = candidates.get_mut(&core_raw::hex(&hash)) {
                    matches.push((folder, root.clone(), name.into()));
                }
            }
        }
        for row in missing {
            if stop() {
                return Ok(Plan::default());
            }
            let matches = &candidates[&row.hash];
            let [(folder, root, path)] = matches.as_slice() else {
                if !matches.is_empty() {
                    plan.ambiguous.push(row.id);
                }
                continue;
            };
            let Ok(identity) = crate::trash::verified_identity(Path::new(path), &row.hash) else {
                continue;
            };
            let dest = crate::sidecar::sidecar_path(path);
            let sidecar = match FileIdentity::capture(&dest) {
                Ok(file) => match crate::sidecar::verified_copy(&dest, &row.hash) {
                    Ok(Some((snapshot, _))) if file.matches(&dest) => Some((file, snapshot)),
                    _ => {
                        plan.ambiguous.push(row.id);
                        continue;
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => {
                    plan.ambiguous.push(row.id);
                    continue;
                }
            };
            plan.candidates.push(Candidate {
                row,
                new_path: path.clone(),
                folder: *folder,
                root: root.clone(),
                identity,
                sidecar,
            });
        }
        Ok(plan)
    }
}

impl Plan {
    /// Never change the image ID. Edits, history, pair links and membership
    /// all stay on that ID. A pending mirror must follow the committed path.
    pub fn apply(self, conn: &Connection) -> Result<Vec<crate::trash::TrashTarget>, LibError> {
        let mut changed = Vec::new();
        if self.candidates.is_empty() {
            return Ok(changed);
        }
        let tx = conn.unchecked_transaction()?;
        for c in self.candidates {
            let r = c.row;
            if !absent(&r.path) || !c.identity.matches(Path::new(&c.new_path)) {
                continue;
            }
            // Matching media bytes do not imply matching edits. A different
            // revision at the new location must survive until explicit review.
            let dest = crate::sidecar::sidecar_path(&c.new_path);
            let safe = match c.sidecar {
                Some((file, mut disk)) => {
                    file.matches(&dest)
                        && crate::sidecar::gather(&tx, r.id)?.is_some_and(|mut catalog| {
                            disk.updated_at = catalog.updated_at;
                            catalog.keywords.sort();
                            disk.keywords.sort();
                            catalog == disk
                        })
                }
                None => crate::trash::confirmed_absent(&dest),
            };
            if !safe {
                tracing::warn!(image_id = r.id, "Conflicting sidecar at rename destination");
                continue;
            }
            if tx.execute(
                "UPDATE images SET path=?1,folder_id=?2,status='present'
                 WHERE id=?3 AND path=?4 AND status=?5 AND lower(hex(content_hash))=?6
                   AND EXISTS (SELECT 1 FROM folders WHERE id=?2 AND path=?7 AND is_watched=1)
                   AND NOT EXISTS (SELECT 1 FROM images WHERE id<>?3 AND (path=?1 OR content_hash=(SELECT content_hash FROM images WHERE id=?3)))",
                params![c.new_path,c.folder,r.id,r.path,r.status,r.hash,c.root])?!=1 {continue;}
            let edited: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM edits WHERE image_id=?1)
                OR EXISTS(SELECT 1 FROM ratings_flags WHERE image_id=?1)
                OR EXISTS(SELECT 1 FROM image_keywords WHERE image_id=?1)
                OR EXISTS(SELECT 1 FROM sidecar_outbox WHERE image_id=?1)",
                [r.id],
                |r| r.get(0),
            )?;
            if edited {
                crate::outbox::queue_metadata(&tx, r.id)?;
            }
            changed.push(crate::trash::TrashTarget {
                id: r.id,
                path: c.new_path,
                hash_hex: r.hash,
            });
        }
        tx.commit()?;
        Ok(changed)
    }
}

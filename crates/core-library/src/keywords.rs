//! Keywords / tags: the `keywords` + `image_keywords` tables. Keywords are flat in v1 (the
//! `parent_id` hierarchy column is unused). Names are unique case-insensitively (migration 002),
//! so [`create_or_get_keyword`] never duplicates.

use crate::error::LibError;
use core_db::rusqlite::{params, Connection, OptionalExtension};

pub use core_model::catalog::KeywordRow;

/// All keywords with present-image counts, ordered by name (for the left nav).
pub fn list_keywords(conn: &Connection) -> Result<Vec<KeywordRow>, LibError> {
    // Counted with ONE grouped pass, not a correlated subquery per keyword. `image_keywords` is
    // indexed only by its `(image_id, keyword_id)` primary key, so a per-keyword `WHERE
    // keyword_id = k.id` has no index to walk and re-scans the whole table — 40 keywords over a
    // 100k catalog measured at ~500 ms, the only left-nav query over its 300 ms budget
    // (`examples/bench_catalog.rs`). The grouped form scans `image_keywords` once and probes
    // `images` by primary key.
    let mut stmt = conn.prepare(
        "SELECT k.id, k.name, COALESCE(c.cnt, 0) AS cnt
         FROM keywords k
         LEFT JOIN (SELECT ik.keyword_id AS kid, COUNT(*) AS cnt
                      FROM image_keywords ik
                      JOIN images i ON i.id = ik.image_id
                     WHERE i.status = 'present'
                     GROUP BY ik.keyword_id) c ON c.kid = k.id
         ORDER BY k.name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(KeywordRow {
            id: r.get(0)?,
            name: r.get(1)?,
            count: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<core_db::rusqlite::Result<Vec<_>>>()?)
}

/// Keywords applied to a single image (count is 0 — not needed for chips).
pub fn keywords_for_image(conn: &Connection, image_id: i64) -> Result<Vec<KeywordRow>, LibError> {
    let mut stmt = conn.prepare(
        "SELECT k.id, k.name FROM keywords k
         JOIN image_keywords ik ON ik.keyword_id = k.id
         WHERE ik.image_id = ?1
         ORDER BY k.name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([image_id], |r| {
        Ok(KeywordRow {
            id: r.get(0)?,
            name: r.get(1)?,
            count: 0,
        })
    })?;
    Ok(rows.collect::<core_db::rusqlite::Result<Vec<_>>>()?)
}

/// Find a keyword by name (case-insensitive) or create it; returns its id.
pub fn create_or_get_keyword(conn: &Connection, name: &str) -> Result<i64, LibError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(LibError::Other("keyword name is empty".into()));
    }
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM keywords WHERE name = ?1 COLLATE NOCASE",
            params![trimmed],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    conn.execute("INSERT INTO keywords(name) VALUES(?1)", params![trimmed])?;
    Ok(conn.last_insert_rowid())
}

/// Create-or-get the keyword `name` and apply it to `image_id`; returns the keyword row.
pub fn add_keyword_to_image(
    conn: &Connection,
    image_id: i64,
    name: &str,
) -> Result<KeywordRow, LibError> {
    let id = create_or_get_keyword(conn, name)?;
    conn.execute(
        "INSERT OR IGNORE INTO image_keywords(image_id, keyword_id) VALUES(?1, ?2)",
        params![image_id, id],
    )?;
    let stored: String = conn.query_row(
        "SELECT name FROM keywords WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    Ok(KeywordRow {
        id,
        name: stored,
        count: 0,
    })
}

/// Create-or-get the keyword `name` and apply it to every image in `image_ids`; returns the row.
pub fn add_keyword_to_images(
    conn: &Connection,
    image_ids: &[i64],
    name: &str,
) -> Result<KeywordRow, LibError> {
    let id = create_or_get_keyword(conn, name)?;
    {
        let mut stmt = conn
            .prepare("INSERT OR IGNORE INTO image_keywords(image_id, keyword_id) VALUES(?1, ?2)")?;
        for &image_id in image_ids {
            stmt.execute(params![image_id, id])?;
        }
    }
    let stored: String = conn.query_row(
        "SELECT name FROM keywords WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    Ok(KeywordRow {
        id,
        name: stored,
        count: 0,
    })
}

/// Remove a keyword from an image (the keyword itself remains in the catalog).
pub fn remove_keyword_from_image(
    conn: &Connection,
    image_id: i64,
    keyword_id: i64,
) -> Result<(), LibError> {
    conn.execute(
        "DELETE FROM image_keywords WHERE image_id = ?1 AND keyword_id = ?2",
        params![image_id, keyword_id],
    )?;
    Ok(())
}

/// Delete a keyword entirely (FK cascade removes its image links).
pub fn delete_keyword(conn: &Connection, keyword_id: i64) -> Result<(), LibError> {
    let tx = conn.unchecked_transaction()?;
    let ids = tx
        .prepare("SELECT image_id FROM image_keywords WHERE keyword_id=?1")?
        .query_map([keyword_id], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    tx.execute("DELETE FROM keywords WHERE id = ?1", params![keyword_id])?;
    for id in ids {
        crate::outbox::queue_metadata(&tx, id)?;
    }
    tx.commit()?;
    Ok(())
}

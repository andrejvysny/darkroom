use thiserror::Error;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("Catalog {} is in use. Close the other Darkroom window or process and retry.", .0.display())]
    InUse(std::path::PathBuf),
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("migration: {0}")]
    Migration(#[from] rusqlite_migration::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("catalog integrity check failed: {0}")]
    Corrupt(String),
    #[error("catalog schema version {found} is newer than this build supports ({supported})")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

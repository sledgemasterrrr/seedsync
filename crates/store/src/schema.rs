//! Database schema and migrations. The schema version is SQLite's
//! `user_version`; each migration runs in its own transaction.

use crate::StoreError;
use rusqlite::Connection;
use std::path::Path;

/// Migrations in order. Index 0 takes version 0 to 1, and so on. Never edit a
/// migration that has shipped; add a new one.
pub(crate) const MIGRATIONS: &[&str] = &[
    // 1: initial schema
    "CREATE TABLE meta (
         key   TEXT PRIMARY KEY NOT NULL,
         value TEXT NOT NULL
     ) STRICT;
     CREATE TABLE settings (
         section TEXT NOT NULL,
         key     TEXT NOT NULL,
         value   TEXT NOT NULL,
         PRIMARY KEY (section, key)
     ) STRICT;
     CREATE TABLE downloaded_files (
         name        TEXT PRIMARY KEY NOT NULL,
         recorded_at INTEGER NOT NULL
     ) STRICT;
     CREATE TABLE extracted_files (
         name        TEXT PRIMARY KEY NOT NULL,
         recorded_at INTEGER NOT NULL
     ) STRICT;
     CREATE TABLE autoqueue_patterns (
         id      INTEGER PRIMARY KEY AUTOINCREMENT,
         pattern TEXT NOT NULL UNIQUE
     ) STRICT;",
    // 2: re-download protection and the persistent download queue
    "ALTER TABLE downloaded_files ADD COLUMN remote_size INTEGER;
     CREATE TABLE redownload_allowed (
         name        TEXT PRIMARY KEY NOT NULL,
         recorded_at INTEGER NOT NULL
     ) STRICT;
     CREATE TABLE queue (
         name     TEXT PRIMARY KEY NOT NULL,
         is_dir   INTEGER NOT NULL,
         position INTEGER NOT NULL,
         attempts INTEGER NOT NULL DEFAULT 0
     ) STRICT;",
    // 3: downloads compared with the seedbox and found identical, and how
    // often a queued download failed that comparison
    "CREATE TABLE checked_files (
         name            TEXT PRIMARY KEY NOT NULL,
         remote_size     INTEGER NOT NULL,
         remote_modified INTEGER,
         remote_tree     INTEGER NOT NULL,
         local_tree      INTEGER NOT NULL,
         recorded_at     INTEGER NOT NULL
     ) STRICT;
     ALTER TABLE queue ADD COLUMN mismatches INTEGER NOT NULL DEFAULT 0;",
];

/// The schema version this build writes.
pub(crate) const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

pub(crate) fn migrate(conn: &mut Connection, path: &Path) -> Result<(), StoreError> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::TooNew {
            path: path.to_owned(),
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current.max(0) as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
        tx.commit()?;
    }
    Ok(())
}

//! Database schema and migrations. The schema version is SQLite's
//! `user_version`; each migration runs in its own transaction.

use crate::StoreError;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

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

/// The file's schema version, refused if a newer SeedSync wrote it.
pub(crate) fn check_version(conn: &Connection, path: &Path) -> Result<i64, StoreError> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::TooNew {
            path: path.to_owned(),
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    Ok(current)
}

pub(crate) fn migrate(conn: &mut Connection, path: &Path) -> Result<(), StoreError> {
    let current = check_version(conn, path)?;
    if (1..SCHEMA_VERSION).contains(&current) && path != Path::new(":memory:") {
        // Older SeedSync refuses a newer database, so going back needs the
        // file as it was: saved first, or nothing is changed.
        let copy = back_up(conn, path, current).map_err(|detail| StoreError::BackupFailed {
            path: path.to_owned(),
            detail,
        })?;
        tracing::info!(
            from = current,
            to = SCHEMA_VERSION,
            copy = %copy.display(),
            "upgrading the database; the old one is saved"
        );
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current.max(0) as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
        tx.commit()?;
    }
    Ok(())
}

/// Saves the database as it is (WAL included) to the first free
/// `<name>.v<version>-backup[.N]` beside it, private to the database's
/// owner like the database itself, synced, and read back to check it.
pub(crate) fn back_up(conn: &Connection, path: &Path, version: i64) -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    #[cfg(test)]
    if FAIL_BACKUP.with(std::cell::Cell::get) {
        return Err("test".into());
    }
    let owner = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let base = format!("{}.v{version}-backup", path.display());
    let mut n = 1u32;
    let (copy, file) = loop {
        let candidate = if n == 1 {
            PathBuf::from(&base)
        } else {
            PathBuf::from(format!("{base}.{n}"))
        };
        // Made empty and private first: the copy holds the password.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
            Err(e) => return Err(format!("{}: {e}", candidate.display())),
        }
    };
    let result = (|| -> Result<(), String> {
        let shown = |e: &dyn std::fmt::Display| format!("{}: {e}", copy.display());
        // The permission set at creation can be narrowed by the umask
        // only, never widened; set it again in case the disk ignored it.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| shown(&e))?;
        if file.metadata().map_err(|e| shown(&e))?.mode() & 0o077 != 0 {
            return Err(shown(&"the file system ignored the permission change"));
        }
        let me = file.metadata().map_err(|e| shown(&e))?;
        if (me.uid(), me.gid()) != (owner.uid(), owner.gid()) {
            std::os::unix::fs::fchown(&file, Some(owner.uid()), Some(owner.gid()))
                .map_err(|e| shown(&format!("can't give it the database's owner ({e})")))?;
        }
        let target = copy.to_str().ok_or_else(|| shown(&"not a UTF-8 path"))?;
        conn.execute("VACUUM INTO ?1", [target])
            .map_err(|e| shown(&e))?;
        std::fs::File::open(&copy)
            .and_then(|f| f.sync_all())
            .map_err(|e| shown(&e))?;
        if let Some(dir) = copy.parent() {
            std::fs::File::open(dir)
                .and_then(|d| d.sync_all())
                .map_err(|e| shown(&e))?;
        }
        // Read it back: whole, and the version it says it is.
        let check = Connection::open_with_flags(&copy, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| shown(&e))?;
        let ok: String = check
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .map_err(|e| shown(&e))?;
        let v: i64 = check
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(|e| shown(&e))?;
        if ok != "ok" || v != version {
            return Err(shown(&format!(
                "the copy doesn't read back ({ok}, version {v})"
            )));
        }
        let m = std::fs::metadata(&copy).map_err(|e| shown(&e))?;
        if m.mode() & 0o077 != 0 || (m.uid(), m.gid()) != (owner.uid(), owner.gid()) {
            return Err(shown(
                &"the copy didn't keep the database's owner and permissions",
            ));
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(copy),
        Err(e) => {
            let _ = std::fs::remove_file(&copy);
            Err(e)
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Makes the next backups fail, for tests.
    pub(crate) static FAIL_BACKUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

//! Persistent storage for SeedSync state and settings.
//!
//! Everything lives in one SQLite database (`seedsync.db`) in the config
//! folder. Each change is a transaction, the database runs in write-ahead-log
//! mode with full sync, and a damaged database is moved aside and replaced
//! with a fresh one instead of stopping the app.
//!
//! [`legacy`] imports `settings.cfg`, `controller.persist` and
//! `autoqueue.persist` from SeedSync v0.8.6 without touching the originals.

pub mod legacy;
mod schema;

use rusqlite::{Connection, OptionalExtension, params};
use seedsync_core::{AutoQueuePattern, CheckedCopy, SettingError, Settings};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub use legacy::ImportReport;

/// File name of the database inside the config folder.
pub const DB_FILE_NAME: &str = "seedsync.db";

/// Errors from the store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// SQLite failed.
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// A file could not be read, written or moved.
    #[error("{action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    /// The database was written by a newer SeedSync.
    #[error(
        "the database at {path} is from a newer SeedSync (schema {found}, this build knows {supported}); \
         upgrade SeedSync or restore an older backup"
    )]
    TooNew {
        path: PathBuf,
        found: i64,
        supported: i64,
    },
    /// A setting value was invalid.
    #[error(transparent)]
    Setting(#[from] SettingError),
    /// The database file can't be made readable by its owner only, so a
    /// password is not written to it.
    #[error(
        "the seedbox password was not saved: {path} can't be made private to its owner ({detail}). \
         Keep the config folder on a disk that supports Linux file permissions (not a network share \
         or FAT/exFAT drive), or log in with an SSH key instead of a password"
    )]
    NotPrivate { path: PathBuf, detail: String },
    /// The database needs upgrading, but a copy of it as it was couldn't
    /// be saved first, so it was left unchanged.
    #[error(
        "the database at {path} must be upgraded for this version, but a copy of it couldn't be saved \
         first ({detail}), so nothing was changed. Free some space in the config folder or fix its \
         permissions, then start SeedSync again"
    )]
    BackupFailed { path: PathBuf, detail: String },
}

/// What happened while opening the store.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpenReport {
    /// If the old database was damaged, where it was moved to. A fresh
    /// database was created in its place.
    pub moved_damaged_db_to: Option<PathBuf>,
}

/// Which list of file names a name belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileList {
    /// Files that finished downloading.
    Downloaded,
    /// Files that were extracted.
    Extracted,
}

impl FileList {
    fn table(self) -> &'static str {
        match self {
            FileList::Downloaded => "downloaded_files",
            FileList::Extracted => "extracted_files",
        }
    }
}

/// One saved queue entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    /// File or folder name.
    pub name: String,
    /// True for a folder.
    pub is_dir: bool,
    /// Failed attempts so far.
    pub attempts: u32,
    /// Downloads that didn't match the seedbox, or went out of date while
    /// they were fetched, so far. Capped, so a copy that never checks out
    /// isn't downloaded over and over, also across restarts.
    pub mismatches: u32,
}

/// The SeedSync database.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
    /// The database file; `None` for an in-memory store.
    path: Option<PathBuf>,
    /// Test hook: pretend making the file private fails.
    #[cfg(test)]
    fail_private: bool,
}

impl Store {
    /// Opens or creates `seedsync.db` in `config_dir`.
    ///
    /// If the existing file is damaged it is renamed to
    /// `seedsync.db.damaged.N` (with its `-wal` and `-shm` files) and a fresh
    /// database is created, so the app keeps running. The report says so.
    pub fn open(config_dir: &Path) -> Result<(Self, OpenReport), StoreError> {
        std::fs::create_dir_all(config_dir).map_err(|source| StoreError::Io {
            action: "creating",
            path: config_dir.to_owned(),
            source,
        })?;
        let path = config_dir.join(DB_FILE_NAME);
        let mut report = OpenReport::default();
        let store = match Self::open_file(&path) {
            Ok(store) => store,
            Err(err) if is_damage(&err) => {
                report.moved_damaged_db_to = Some(move_aside(&path)?);
                Self::open_file(&path)?
            }
            Err(err) => return Err(err),
        };
        Ok((store, report))
    }

    /// A store that lives only in memory, for tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        schema::migrate(&mut conn, Path::new(":memory:"))?;
        Ok(Self::with(conn, None))
    }

    /// Opens an existing `seedsync.db` to read from it next to a running
    /// SeedSync. Nothing in it can be changed through this store: no
    /// migration, no repair, no new file if it is missing.
    pub fn open_read_only(config_dir: &Path) -> Result<Self, StoreError> {
        let path = config_dir.join(DB_FILE_NAME);
        let conn = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        schema::check_version(&conn, &path)?;
        Ok(Self::with(conn, Some(path)))
    }

    fn open_file(path: &Path) -> Result<Self, StoreError> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        if let Err((p, e)) = restrict_permissions(path) {
            // Opening still works (the app must start to show the problem);
            // saving a password refuses instead.
            tracing::warn!(path = %p.display(), error = %e, "could not make the database private");
        }
        conn.pragma_update(None, "synchronous", "FULL")?;
        let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some(check),
            )));
        }
        schema::migrate(&mut conn, path)?;
        Ok(Self::with(conn, Some(path.to_owned())))
    }

    fn with(conn: Connection, path: Option<PathBuf>) -> Self {
        Self {
            conn,
            path,
            #[cfg(test)]
            fail_private: false,
        }
    }

    /// Fails unless the database (and its `-wal` and `-shm` files) is
    /// readable by its owner only. Checked right before a password is
    /// written, so a password never lands in a file others can read.
    fn ensure_private(&self) -> Result<(), StoreError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        #[cfg(test)]
        if self.fail_private {
            return Err(StoreError::NotPrivate {
                path: path.clone(),
                detail: "test".into(),
            });
        }
        restrict_permissions(path).map_err(|(p, e)| StoreError::NotPrivate {
            path: p,
            detail: e.to_string(),
        })
    }

    fn check_before_saving(&self, settings: &Settings) -> Result<(), StoreError> {
        if settings.lftp.remote_password.is_empty() {
            Ok(())
        } else {
            self.ensure_private()
        }
    }

    // ---- settings ----

    /// Loads settings. Keys not in the database get their defaults. A stored
    /// value that is no longer valid also falls back to its default, and is
    /// returned in the list so it can be logged.
    pub fn load_settings(&self) -> Result<(Settings, Vec<SettingError>), StoreError> {
        let mut settings = Settings::default();
        let mut problems = Vec::new();
        let mut stmt = self
            .conn
            .prepare("SELECT section, key, value FROM settings ORDER BY section, key")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (section, key, value) = row?;
            if let Err(e) = settings.set(&section, &key, &value) {
                problems.push(e);
            }
        }
        Ok((settings, problems))
    }

    /// Saves every setting in one transaction.
    ///
    /// A non-empty seedbox password is only written if the database is
    /// private to its owner ([`StoreError::NotPrivate`] otherwise).
    pub fn save_settings(&mut self, settings: &Settings) -> Result<(), StoreError> {
        self.check_before_saving(settings)?;
        let tx = self.conn.transaction()?;
        write_settings(&tx, settings)?;
        tx.commit()?;
        Ok(())
    }

    /// Validates and saves one setting from text, and returns the updated
    /// settings. Nothing is saved if the value is invalid.
    pub fn set_setting(
        &mut self,
        section: &str,
        key: &str,
        value: &str,
    ) -> Result<Settings, StoreError> {
        let (mut settings, _) = self.load_settings()?;
        settings.set(section, key, value)?;
        self.check_before_saving(&settings)?;
        let stored = settings.get(section, key)?;
        self.conn.execute(
            "INSERT INTO settings (section, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT (section, key) DO UPDATE SET value = excluded.value",
            params![section, key, stored],
        )?;
        Ok(settings)
    }

    // ---- downloaded and extracted file names ----

    /// Records a file name in a list. Returns false if it was already there.
    pub fn add_file(&self, list: FileList, name: &str) -> Result<bool, StoreError> {
        let sql = format!(
            "INSERT OR IGNORE INTO {} (name, recorded_at) VALUES (?1, ?2)",
            list.table()
        );
        Ok(self.conn.execute(&sql, params![name, now()])? == 1)
    }

    /// Removes a file name from a list. Returns false if it was not there.
    pub fn remove_file(&self, list: FileList, name: &str) -> Result<bool, StoreError> {
        let sql = format!("DELETE FROM {} WHERE name = ?1", list.table());
        Ok(self.conn.execute(&sql, params![name])? == 1)
    }

    /// Every file name in a list, sorted.
    pub fn files(&self, list: FileList) -> Result<BTreeSet<String>, StoreError> {
        let sql = format!("SELECT name FROM {}", list.table());
        let mut stmt = self.conn.prepare(&sql)?;
        let names = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        Ok(names)
    }

    // ---- download history and re-download protection ----

    /// Records a finished download with the size it had on the seedbox, so
    /// auto-queue can tell later whether the seedbox copy has grown.
    pub fn record_download(&self, name: &str, remote_size: Option<u64>) -> Result<(), StoreError> {
        let size = remote_size.map(|s| i64::try_from(s).unwrap_or(i64::MAX));
        self.conn.execute(
            "INSERT INTO downloaded_files (name, recorded_at, remote_size) VALUES (?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET recorded_at = excluded.recorded_at,
                                             remote_size = excluded.remote_size",
            params![name, now(), size],
        )?;
        Ok(())
    }

    /// Every downloaded name with its recorded seedbox size.
    pub fn download_history(&self) -> Result<BTreeMap<String, Option<u64>>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, remote_size FROM downloaded_files")?;
        let rows = stmt.query_map([], |r| {
            let size: Option<i64> = r.get(1)?;
            Ok((
                r.get::<_, String>(0)?,
                size.and_then(|s| u64::try_from(s).ok()),
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---- downloads checked against the seedbox ----

    /// Records that the local copy of `name` matched the seedbox's, and
    /// what the seedbox's copy was then.
    pub fn record_checked(&self, name: &str, copy: CheckedCopy) -> Result<(), StoreError> {
        let size = i64::try_from(copy.size).unwrap_or(i64::MAX);
        self.conn.execute(
            "INSERT INTO checked_files
                 (name, remote_size, remote_modified, remote_tree, local_tree, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(name) DO UPDATE SET remote_size = excluded.remote_size,
                                             remote_modified = excluded.remote_modified,
                                             remote_tree = excluded.remote_tree,
                                             local_tree = excluded.local_tree,
                                             recorded_at = excluded.recorded_at",
            params![
                name,
                size,
                copy.modified,
                // Stored bit for bit: SQLite integers are signed.
                copy.remote_tree.cast_signed(),
                copy.local_tree.cast_signed(),
                now()
            ],
        )?;
        Ok(())
    }

    /// Forgets the check of `name` (its local copy is gone or replaced).
    pub fn forget_checked(&self, name: &str) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM checked_files WHERE name = ?1", params![name])?;
        Ok(())
    }

    /// Every checked name with what the seedbox's copy was then.
    pub fn checked(&self) -> Result<BTreeMap<String, CheckedCopy>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT name, remote_size, remote_modified, remote_tree, local_tree FROM checked_files",
        )?;
        let rows = stmt.query_map([], |r| {
            let size: i64 = r.get(1)?;
            Ok((
                r.get::<_, String>(0)?,
                CheckedCopy {
                    size: u64::try_from(size).unwrap_or(0),
                    modified: r.get(2)?,
                    remote_tree: r.get::<_, i64>(3)?.cast_unsigned(),
                    local_tree: r.get::<_, i64>(4)?.cast_unsigned(),
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Turns re-download protection off (`allowed`) or back on for a name.
    pub fn set_redownload_allowed(&self, name: &str, allowed: bool) -> Result<(), StoreError> {
        if allowed {
            self.conn.execute(
                "INSERT OR IGNORE INTO redownload_allowed (name, recorded_at) VALUES (?1, ?2)",
                params![name, now()],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM redownload_allowed WHERE name = ?1",
                params![name],
            )?;
        }
        Ok(())
    }

    /// Names with re-download protection turned off.
    pub fn redownload_allowed(&self) -> Result<BTreeSet<String>, StoreError> {
        let mut stmt = self.conn.prepare("SELECT name FROM redownload_allowed")?;
        let names = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        Ok(names)
    }

    // ---- download queue (survives restarts) ----

    /// Replaces the saved queue with `items`, in order. One transaction, so a
    /// crash leaves either the old queue or the new one.
    pub fn save_queue(&mut self, items: &[QueueEntry]) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM queue", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO queue (name, is_dir, position, attempts, mismatches)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (pos, item) in items.iter().enumerate() {
                stmt.execute(params![
                    item.name,
                    item.is_dir,
                    i64::try_from(pos).unwrap_or(i64::MAX),
                    i64::from(item.attempts),
                    i64::from(item.mismatches)
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The saved queue, in order.
    pub fn queue(&self) -> Result<Vec<QueueEntry>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, is_dir, attempts, mismatches FROM queue ORDER BY position")?;
        let rows = stmt.query_map([], |r| {
            let attempts: i64 = r.get(2)?;
            let mismatches: i64 = r.get(3)?;
            Ok(QueueEntry {
                name: r.get(0)?,
                is_dir: r.get(1)?,
                attempts: u32::try_from(attempts).unwrap_or(u32::MAX),
                mismatches: u32::try_from(mismatches).unwrap_or(u32::MAX),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---- small values ----

    /// Reads a stored value, such as the seedbox's pinned host key.
    pub fn value(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.meta(key)
    }

    /// Stores a small value.
    pub fn set_value(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Removes a small value.
    pub fn remove_value(&self, key: &str) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM meta WHERE key = ?1", params![key])?;
        Ok(())
    }

    // ---- auto-queue patterns ----

    /// Adds a pattern. Returns false if it was already there.
    pub fn add_pattern(&self, pattern: &AutoQueuePattern) -> Result<bool, StoreError> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO autoqueue_patterns (pattern) VALUES (?1)",
            params![pattern.as_str()],
        )? == 1)
    }

    /// Removes a pattern. Returns false if it was not there.
    pub fn remove_pattern(&self, pattern: &AutoQueuePattern) -> Result<bool, StoreError> {
        Ok(self.conn.execute(
            "DELETE FROM autoqueue_patterns WHERE pattern = ?1",
            params![pattern.as_str()],
        )? == 1)
    }

    /// Every pattern, in the order they were added. Rows that are no longer
    /// valid patterns are skipped.
    pub fn patterns(&self) -> Result<Vec<AutoQueuePattern>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT pattern FROM autoqueue_patterns ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(p) = AutoQueuePattern::new(row?) {
                out.push(p);
            }
        }
        Ok(out)
    }

    // ---- legacy import ----

    /// True once a legacy import has completed.
    pub fn legacy_import_done(&self) -> Result<bool, StoreError> {
        Ok(self.meta(legacy::META_IMPORTED_AT)?.is_some())
    }

    /// Imports SeedSync v0.8.6 files from `legacy_config_dir`. See [`legacy`].
    pub fn import_legacy(&mut self, legacy_config_dir: &Path) -> Result<ImportReport, StoreError> {
        legacy::import(self, legacy_config_dir)
    }

    fn meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }
}

fn write_settings(conn: &Connection, settings: &Settings) -> Result<(), StoreError> {
    let mut stmt = conn.prepare(
        "INSERT INTO settings (section, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT (section, key) DO UPDATE SET value = excluded.value",
    )?;
    for (section, key, value) in settings.entries() {
        stmt.execute(params![section, key, value])?;
    }
    Ok(())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn is_damage(err: &StoreError) -> bool {
    match err {
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(e, _)) => matches!(
            e.code,
            rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
        ),
        _ => false,
    }
}

/// The database holds the seedbox password, so only its owner may read it.
/// SQLite gives the `-wal` and `-shm` files the database's permissions;
/// existing ones are fixed too. Fails with the first file that can't be made
/// private, or whose permissions don't stick (some network shares and FAT
/// drives accept the change but ignore it).
fn restrict_permissions(path: &Path) -> Result<(), (PathBuf, std::io::Error)> {
    use std::os::unix::fs::PermissionsExt;
    let name = path.as_os_str().to_owned();
    for suffix in ["", "-wal", "-shm"] {
        let mut p = name.clone();
        p.push(suffix);
        let p = PathBuf::from(p);
        let Ok(meta) = std::fs::metadata(&p) else {
            continue;
        };
        if meta.permissions().mode() & 0o077 == 0 {
            continue;
        }
        let fixed = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))
            .and_then(|()| std::fs::metadata(&p))
            .and_then(|m| {
                if m.permissions().mode() & 0o077 == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::other(
                        "the file system ignored the permission change",
                    ))
                }
            });
        if let Err(e) = fixed {
            return Err((p, e));
        }
    }
    Ok(())
}

/// Renames a damaged database and its side files to the first free
/// `<name>.damaged.N` and returns the new path of the main file.
fn move_aside(path: &Path) -> Result<PathBuf, StoreError> {
    let base = path.as_os_str().to_owned();
    let mut n = 1u32;
    let target = loop {
        let mut candidate = base.clone();
        candidate.push(format!(".damaged.{n}"));
        let candidate = PathBuf::from(candidate);
        if !candidate.exists() {
            break candidate;
        }
        n += 1;
    };
    for suffix in ["", "-wal", "-shm"] {
        let mut from = base.clone();
        from.push(suffix);
        let from = PathBuf::from(from);
        if !from.exists() {
            continue;
        }
        let mut to = target.clone().into_os_string();
        to.push(suffix);
        std::fs::rename(&from, &to).map_err(|source| StoreError::Io {
            action: "moving damaged database",
            path: from.clone(),
            source,
        })?;
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pat(p: &str) -> AutoQueuePattern {
        AutoQueuePattern::new(p).unwrap()
    }

    #[test]
    fn fresh_store_has_default_settings() {
        let store = Store::open_in_memory().unwrap();
        let (settings, problems) = store.load_settings().unwrap();
        assert_eq!(settings, Settings::default());
        assert!(problems.is_empty());
    }

    #[test]
    fn database_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILE_NAME);
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (mut store, _) = Store::open(dir.path()).unwrap();
        store.save_settings(&Settings::default()).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let p = dir.path().join(format!("{DB_FILE_NAME}{suffix}"));
            if let Ok(m) = std::fs::metadata(&p) {
                assert_eq!(m.permissions().mode() & 0o777, 0o600, "{}", p.display());
            }
        }
    }

    /// Review finding 7: a password is never written to a database others
    /// could read. Other settings still save.
    #[test]
    fn password_is_not_saved_when_the_database_cannot_be_private() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = Store::open(dir.path()).unwrap();
        store.fail_private = true;
        let mut s = Settings::default();
        s.lftp.remote_address = "seedbox.example".into();
        store.save_settings(&s).unwrap();
        s.lftp.remote_password = seedsync_core::Secret::new("hunter2");
        let err = store.save_settings(&s).unwrap_err();
        assert!(matches!(err, StoreError::NotPrivate { .. }), "{err}");
        assert!(!err.to_string().contains("hunter2"));
        assert!(err.to_string().contains("SSH key"), "{err}");
        let err = store
            .set_setting("Lftp", "remote_password", "hunter2")
            .unwrap_err();
        assert!(matches!(err, StoreError::NotPrivate { .. }), "{err}");
        let (saved, _) = store.load_settings().unwrap();
        assert!(saved.lftp.remote_password.is_empty());
        assert_eq!(saved.lftp.remote_address, "seedbox.example");
        let raw: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM settings WHERE value LIKE '%hunter2%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw, 0);
    }

    #[test]
    fn permissions_are_fixed_and_checked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILE_NAME);
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(restrict_permissions(&path).is_ok());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // A missing file is fine (nothing to protect yet).
        assert!(restrict_permissions(&dir.path().join("nope.db")).is_ok());
    }

    #[test]
    fn settings_round_trip_and_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Settings::default();
        s.lftp.remote_address = "seedbox.example".into();
        s.lftp.remote_password = seedsync_core::Secret::new("p%ss");
        s.web.port = std::num::NonZeroU16::new(9999).unwrap();
        {
            let (mut store, report) = Store::open(dir.path()).unwrap();
            assert_eq!(report, OpenReport::default());
            store.save_settings(&s).unwrap();
        }
        let (store, _) = Store::open(dir.path()).unwrap();
        assert_eq!(store.load_settings().unwrap().0, s);
    }

    #[test]
    fn set_setting_validates_before_saving() {
        let mut store = Store::open_in_memory().unwrap();
        assert!(store.set_setting("Web", "port", "0").is_err());
        assert!(store.set_setting("Nope", "x", "1").is_err());
        assert_eq!(store.load_settings().unwrap().0, Settings::default());
        let s = store.set_setting("Web", "port", "8081").unwrap();
        assert_eq!(s.web.port.get(), 8081);
        assert_eq!(store.load_settings().unwrap().0.web.port.get(), 8081);
    }

    #[test]
    fn bad_stored_value_falls_back_to_default() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute(
                "INSERT INTO settings VALUES ('Web', 'port', 'garbage'), ('Old', 'x', '1')",
                [],
            )
            .unwrap();
        let (settings, problems) = store.load_settings().unwrap();
        assert_eq!(settings.web.port.get(), 8800);
        assert_eq!(problems.len(), 2);
    }

    #[test]
    fn file_lists() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.add_file(FileList::Downloaded, "a").unwrap());
        assert!(!store.add_file(FileList::Downloaded, "a").unwrap());
        assert!(store.add_file(FileList::Downloaded, "b").unwrap());
        assert!(store.add_file(FileList::Extracted, "a").unwrap());
        assert_eq!(
            store.files(FileList::Downloaded).unwrap(),
            BTreeSet::from(["a".to_owned(), "b".to_owned()])
        );
        assert!(store.remove_file(FileList::Downloaded, "a").unwrap());
        assert!(!store.remove_file(FileList::Downloaded, "a").unwrap());
        assert_eq!(store.files(FileList::Downloaded).unwrap().len(), 1);
        assert_eq!(store.files(FileList::Extracted).unwrap().len(), 1);
    }

    #[test]
    fn checked_downloads_are_remembered_and_forgotten() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.checked().unwrap().is_empty());
        let a = CheckedCopy {
            size: 10,
            modified: Some(5),
            remote_tree: 1,
            local_tree: u64::MAX,
        };
        let b = CheckedCopy {
            size: u64::MAX,
            modified: None,
            remote_tree: 0,
            local_tree: 7,
        };
        store.record_checked("a", a).unwrap();
        store.record_checked("b", b).unwrap();
        let newer = CheckedCopy {
            size: 11,
            modified: Some(6),
            remote_tree: u64::MAX - 1,
            local_tree: 3,
        };
        store.record_checked("a", newer).unwrap();
        let all = store.checked().unwrap();
        assert_eq!(all.get("a"), Some(&newer));
        // Sizes past i64 are kept as the largest the database holds.
        assert_eq!(all.get("b").unwrap().size, i64::MAX as u64);
        store.forget_checked("a").unwrap();
        store.forget_checked("never").unwrap();
        assert_eq!(store.checked().unwrap().len(), 1);
    }

    #[test]
    fn download_history_and_protection() {
        let store = Store::open_in_memory().unwrap();
        store.add_file(FileList::Downloaded, "old").unwrap();
        store.record_download("new", Some(42)).unwrap();
        store.record_download("new", Some(50)).unwrap();
        let h = store.download_history().unwrap();
        assert_eq!(h.get("old"), Some(&None));
        assert_eq!(h.get("new"), Some(&Some(50)));
        assert!(store.files(FileList::Downloaded).unwrap().contains("new"));

        store.set_redownload_allowed("new", true).unwrap();
        store.set_redownload_allowed("new", true).unwrap();
        assert_eq!(store.redownload_allowed().unwrap().len(), 1);
        store.set_redownload_allowed("new", false).unwrap();
        assert!(store.redownload_allowed().unwrap().is_empty());
    }

    #[test]
    fn queue_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let items = vec![
            QueueEntry {
                name: "b".into(),
                is_dir: true,
                attempts: 2,
                mismatches: 1,
            },
            QueueEntry {
                name: "a".into(),
                is_dir: false,
                attempts: 0,
                mismatches: 0,
            },
        ];
        {
            let (mut store, _) = Store::open(dir.path()).unwrap();
            store.save_queue(&items).unwrap();
            store.set_value("host_key", "SHA256:abc").unwrap();
        }
        let (mut store, _) = Store::open(dir.path()).unwrap();
        assert_eq!(store.queue().unwrap(), items);
        assert_eq!(
            store.value("host_key").unwrap().as_deref(),
            Some("SHA256:abc")
        );
        store.save_queue(&items[1..]).unwrap();
        assert_eq!(store.queue().unwrap(), items[1..]);
        store.remove_value("host_key").unwrap();
        assert_eq!(store.value("host_key").unwrap(), None);
    }

    #[test]
    fn version_1_database_upgrades_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILE_NAME);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(schema::MIGRATIONS[0]).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute(
                "INSERT INTO downloaded_files (name, recorded_at) VALUES ('kept', 1)",
                [],
            )
            .unwrap();
        }
        let (store, _) = Store::open(dir.path()).unwrap();
        assert_eq!(store.download_history().unwrap().get("kept"), Some(&None));
        assert!(store.queue().unwrap().is_empty());
    }

    /// The coordinator's ask: 1.0.0 refuses a newer database, so the one
    /// before an upgrade is saved beside it, private, and going back to it
    /// works. If it can't be saved, nothing is upgraded.
    #[test]
    fn an_upgrade_saves_the_old_database_first() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILE_NAME);
        let make_v2 = || {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            for sql in &schema::MIGRATIONS[..2] {
                conn.execute_batch(sql).unwrap();
            }
            conn.pragma_update(None, "user_version", 2).unwrap();
            conn.execute(
                "INSERT INTO downloaded_files (name, recorded_at) VALUES ('kept', 1)",
                [],
            )
            .unwrap();
            // Left open: the row is still only in the WAL when the copy
            // is made.
            conn
        };
        let open_v2 = make_v2();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        schema::FAIL_BACKUP.with(|f| f.set(true));
        let err = Store::open(dir.path()).unwrap_err();
        schema::FAIL_BACKUP.with(|f| f.set(false));
        assert!(matches!(err, StoreError::BackupFailed { .. }), "{err}");
        assert!(err.to_string().contains("nothing was changed"), "{err}");
        {
            let c = Connection::open(&path).unwrap();
            let v: i64 = c
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(v, 2, "not upgraded without a copy");
        }

        let (store, _) = Store::open(dir.path()).unwrap();
        drop(open_v2);
        let copy = dir.path().join("seedsync.db.v2-backup");
        let m = std::fs::metadata(&copy).unwrap();
        let db = std::fs::metadata(&path).unwrap();
        assert_eq!(m.mode() & 0o777, 0o600);
        assert_eq!((m.uid(), m.gid()), (db.uid(), db.gid()));
        assert_eq!(store.download_history().unwrap().get("kept"), Some(&None));
        drop(store);

        // Going back: the copy is a whole version 2 database with the row
        // that was only in the WAL.
        for side in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{side}", path.display()));
        }
        std::fs::copy(&copy, &path).unwrap();
        let c = Connection::open(&path).unwrap();
        let v: i64 = c
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, 2);
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM downloaded_files WHERE name = 'kept'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        drop(c);
        // A second upgrade never overwrites the first copy.
        drop(Store::open(dir.path()).unwrap());
        assert!(dir.path().join("seedsync.db.v2-backup.2").exists());
        assert_eq!(std::fs::read(&copy).unwrap().len() as u64, m.len());
    }

    #[test]
    fn read_only_reads_beside_a_running_store_and_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Store::open_read_only(dir.path()).is_err());
        assert!(
            !dir.path().join(DB_FILE_NAME).exists(),
            "must not create one"
        );
        let (mut running, _) = Store::open(dir.path()).unwrap();
        let mut settings = Settings::default();
        settings.lftp.remote_address = "box.example".into();
        running.save_settings(&settings).unwrap();
        let store = Store::open_read_only(dir.path()).unwrap();
        assert_eq!(
            store.load_settings().unwrap().0.lftp.remote_address,
            "box.example"
        );
        assert!(store.set_value("k", "v").is_err());
        assert_eq!(running.value("k").unwrap(), None);
        running.set_value("k", "v").unwrap();
    }

    #[test]
    fn patterns_keep_order_and_dedupe() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.add_pattern(&pat("b")).unwrap());
        assert!(store.add_pattern(&pat("a")).unwrap());
        assert!(!store.add_pattern(&pat("b")).unwrap());
        assert_eq!(store.patterns().unwrap(), vec![pat("b"), pat("a")]);
        assert!(store.remove_pattern(&pat("b")).unwrap());
        assert!(!store.remove_pattern(&pat("b")).unwrap());
        assert_eq!(store.patterns().unwrap(), vec![pat("a")]);
    }

    #[test]
    fn damaged_database_is_moved_aside_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILE_NAME);
        std::fs::write(&db, vec![0xAB; 8192]).unwrap();
        let (store, report) = Store::open(dir.path()).unwrap();
        let moved = report.moved_damaged_db_to.unwrap();
        assert_eq!(moved, dir.path().join("seedsync.db.damaged.1"));
        assert_eq!(std::fs::read(&moved).unwrap(), vec![0xAB; 8192]);
        assert_eq!(store.load_settings().unwrap().0, Settings::default());
        drop(store);
        // A second damaged file goes to the next free name.
        std::fs::write(&db, vec![0xCD; 8192]).unwrap();
        let (_, report) = Store::open(dir.path()).unwrap();
        assert_eq!(
            report.moved_damaged_db_to.unwrap(),
            dir.path().join("seedsync.db.damaged.2")
        );
    }

    #[test]
    fn newer_schema_is_refused_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::open(dir.path()).unwrap());
        {
            let conn = Connection::open(dir.path().join(DB_FILE_NAME)).unwrap();
            conn.pragma_update(None, "user_version", 999).unwrap();
        }
        let err = Store::open(dir.path()).unwrap_err();
        assert!(
            matches!(err, StoreError::TooNew { found: 999, .. }),
            "{err}"
        );
    }
}

//! Keeps the database owned by whoever owns the config folder.
//!
//! `docker exec seedsync seedsync benchmark ...` and Docker's health check
//! run as root, while SeedSync itself runs as your PUID. If one of those
//! commands created `seedsync.db` or its `-wal`/`-shm` files as root,
//! SeedSync could no longer write its own database. So the commands that
//! open the database hand any such file back to the folder's owner.

use seedsync_store::DB_FILE_NAME;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// True if SeedSync's database exists in `config_dir`.
pub fn db_exists(config_dir: &Path) -> bool {
    config_dir.join(DB_FILE_NAME).is_file()
}

/// Gives `seedsync.db*` in `config_dir` the folder's owner and group where
/// they differ. Only root can change owners; for anyone else this finds
/// nothing to do, because the files are already theirs.
pub fn match_config_owner(config_dir: &Path) {
    let Ok(dir) = std::fs::metadata(config_dir) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(config_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(DB_FILE_NAME) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && (meta.uid() != dir.uid() || meta.gid() != dir.gid())
        {
            let _ = std::os::unix::fs::chown(entry.path(), Some(dir.uid()), Some(dir.gid()));
        }
    }
}

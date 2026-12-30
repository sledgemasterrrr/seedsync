//! Scanning the local download folder.
//!
//! Matches SeedSync v0.8.6: lftp status files are hidden, a partial file's
//! size comes from its lftp status file, and with temp files on, `name.lftp`
//! is shown as `name`. Unlike v0.8.6, an unreadable or vanishing entry is
//! skipped with a warning instead of failing the whole scan, and folder
//! symlink loops are detected.

use crate::error::RemoteError;
use crate::remote_scan::LFTP_STATUS_SUFFIX;
use seedsync_core::ScannedFile;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// The suffix lftp gives temp files when `use_temp_file` is on.
pub const LFTP_TEMP_SUFFIX: &str = ".lftp";

/// The outcome of a local scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalScan {
    /// Top-level files and folders, sorted by name.
    pub files: Vec<ScannedFile>,
    /// Entries that were skipped and why.
    pub warnings: Vec<String>,
}

/// Scans the local download folder.
#[derive(Debug, Clone)]
pub struct LocalScanner {
    root: PathBuf,
    temp_suffix: Option<String>,
}

impl LocalScanner {
    /// A scanner for `root`. With `use_temp_file`, lftp temp names are shown
    /// under their final name.
    pub fn new(root: impl Into<PathBuf>, use_temp_file: bool) -> Self {
        Self {
            root: root.into(),
            temp_suffix: use_temp_file.then(|| LFTP_TEMP_SUFFIX.to_owned()),
        }
    }

    /// Scans the whole folder. Blocking: call from a blocking thread.
    pub fn scan(&self) -> Result<LocalScan, RemoteError> {
        let meta = fs::metadata(&self.root)
            .map_err(|_| RemoteError::LocalPathMissing(self.root.display().to_string()))?;
        if !meta.is_dir() {
            return Err(RemoteError::LocalPathMissing(
                self.root.display().to_string(),
            ));
        }
        let mut warnings = Vec::new();
        let mut visited = HashSet::from([(meta.dev(), meta.ino())]);
        let files = self
            .children(&self.root, &mut visited, &mut warnings)
            .map_err(|source| RemoteError::LocalIo {
                path: self.root.display().to_string(),
                source,
            })?;
        Ok(LocalScan { files, warnings })
    }

    /// Scans one top-level entry by name, also finding it under its temp
    /// name. `Ok(None)` if it does not exist.
    pub fn scan_single(&self, name: &str) -> Result<Option<ScannedFile>, RemoteError> {
        let mut path = self.root.join(name);
        if !path.exists() {
            match &self.temp_suffix {
                Some(sfx) if self.root.join(format!("{name}{sfx}")).is_file() => {
                    path = self.root.join(format!("{name}{sfx}"));
                }
                _ => return Ok(None),
            }
        }
        let mut warnings = Vec::new();
        let mut visited = HashSet::new();
        Ok(self.entry(&path, name.to_owned(), &mut visited, &mut warnings))
    }

    fn children(
        &self,
        dir: &Path,
        visited: &mut HashSet<(u64, u64)>,
        warnings: &mut Vec<String>,
    ) -> std::io::Result<Vec<ScannedFile>> {
        let mut out: Vec<ScannedFile> = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    warnings.push(format!("skipped an entry in {}: {e}", dir.display()));
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(LFTP_STATUS_SUFFIX)
                || name.starts_with(seedsync_core::STAGING_PREFIX)
                || name == seedsync_core::JOBS_DIR
                || name == seedsync_core::FETCH_DIR
            {
                // lftp's progress files, extractions not yet in place, and
                // SeedSync's own download bookkeeping.
                continue;
            }
            let shown = match &self.temp_suffix {
                Some(sfx) if name != *sfx && name.ends_with(sfx.as_str()) => {
                    name[..name.len() - sfx.len()].to_owned()
                }
                _ => name,
            };
            if let Some(file) = self.entry(&entry.path(), shown, visited, warnings) {
                out.push(file);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        // A real file and its temp name can briefly both exist; keep one.
        out.dedup_by(|b, a| {
            if a.name == b.name {
                a.size = a.size.max(b.size);
                true
            } else {
                false
            }
        });
        Ok(out)
    }

    fn entry(
        &self,
        path: &Path,
        name: String,
        visited: &mut HashSet<(u64, u64)>,
        warnings: &mut Vec<String>,
    ) -> Option<ScannedFile> {
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            // Deleted while we were scanning: not an error.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                warnings.push(format!("skipped {}: {e}", path.display()));
                return None;
            }
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok());
        if meta.is_dir() {
            let id = (meta.dev(), meta.ino());
            if !visited.insert(id) {
                warnings.push(format!("skipped {} (folder link loop)", path.display()));
                return None;
            }
            let children = match self.children(path, visited, warnings) {
                Ok(c) => c,
                Err(e) => {
                    warnings.push(format!("can't read {}: {e}", path.display()));
                    Vec::new()
                }
            };
            visited.remove(&id);
            Some(ScannedFile::dir(name, modified, children))
        } else {
            let mut status_path = path.as_os_str().to_owned();
            status_path.push(LFTP_STATUS_SUFFIX);
            let size = match fs::read_to_string(PathBuf::from(status_path)) {
                Ok(status) => pget_status_size(&status),
                Err(_) => meta.len(),
            };
            Some(ScannedFile::file(name, size, modified))
        }
    }
}

/// Bytes actually downloaded, from an lftp `.lftp-pget-status` file: the
/// total size minus the parts each connection has not fetched yet. Returns 0
/// for anything malformed, as SeedSync v0.8.6 did.
pub fn pget_status_size(status: &str) -> u64 {
    let mut lines = status.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(total) = lines
        .next()
        .and_then(|l| l.strip_prefix("size="))
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return 0;
    };
    let field = |line: Option<&str>, key: &str| -> Option<u64> {
        let (left, value) = line?.split_once('=')?;
        let (index, name) = left.split_once('.')?;
        if name != key || index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    };
    let mut missing: u64 = 0;
    while let Some(pos_line) = lines.next() {
        let (Some(pos), Some(limit)) = (field(Some(pos_line), "pos"), field(lines.next(), "limit"))
        else {
            return 0;
        };
        missing = missing.saturating_add(limit.saturating_sub(pos));
    }
    total.saturating_sub(missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pget_status_matches_legacy_examples() {
        // Two chunks, each partly fetched.
        let s = "size=1000\n0.pos=100\n0.limit=500\n1.pos=600\n1.limit=1000\n";
        assert_eq!(pget_status_size(s), 1000 - 400 - 400);
        assert_eq!(pget_status_size("size=42\n"), 42);
        assert_eq!(pget_status_size(""), 0);
        assert_eq!(pget_status_size("nope=1"), 0);
        assert_eq!(pget_status_size("size=10\n0.pos=1\n"), 0);
        assert_eq!(pget_status_size("size=10\n0.pos=1\nx.limit=3"), 0);
    }

    fn write(path: &Path, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![0u8; bytes]).unwrap();
    }

    #[test]
    fn scans_tree_hides_status_files_and_uses_their_size() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(&r.join("b.mkv"), 300);
        fs::write(
            r.join("b.mkv.lftp-pget-status"),
            "size=1000\n0.pos=300\n0.limit=1000\n",
        )
        .unwrap();
        write(&r.join("Show/e1.mkv"), 10);
        write(&r.join("Show/sub/e2.mkv"), 5);
        fs::create_dir_all(r.join("Empty")).unwrap();

        let scan = LocalScanner::new(r, false).scan().unwrap();
        assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);
        let names: Vec<_> = scan.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Empty", "Show", "b.mkv"]);
        assert_eq!(scan.files[1].size, 15);
        assert_eq!(scan.files[2].size, 300, "1000 total - 700 missing");
        assert_eq!(scan.files[0].size, 0);
    }

    #[test]
    fn temp_suffix_is_stripped_only_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("movie.mkv.lftp"), 7);
        write(&dir.path().join(".lftp"), 1);
        let on = LocalScanner::new(dir.path(), true).scan().unwrap();
        let names: Vec<_> = on.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, [".lftp", "movie.mkv"]);
        let off = LocalScanner::new(dir.path(), false).scan().unwrap();
        assert!(off.files.iter().any(|f| f.name == "movie.mkv.lftp"));

        let single = LocalScanner::new(dir.path(), true)
            .scan_single("movie.mkv")
            .unwrap()
            .unwrap();
        assert_eq!(single.size, 7);
        assert!(
            LocalScanner::new(dir.path(), false)
                .scan_single("movie.mkv")
                .unwrap()
                .is_none()
        );
    }

    /// Extractions not yet moved into place, and native-engine source
    /// records, are never listed.
    #[test]
    fn work_files_are_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        fs::create_dir_all(r.join(".seedsync-extract-1-0/src")).unwrap();
        write(&r.join(".seedsync-extract-1-0/src/a.bin"), 5);
        write(&r.join(".seedsync-source-x.bin.lftp-pget-status"), 5);
        fs::create_dir_all(r.join(".seedsync-jobs")).unwrap();
        write(&r.join(".seedsync-jobs/x.bin"), 0);
        fs::create_dir_all(r.join(".seedsync-fetch")).unwrap();
        write(&r.join(".seedsync-fetch/x.bin"), 5);
        fs::create_dir_all(r.join("Show/.seedsync-extract-2-0")).unwrap();
        write(&r.join("Show/e01.mkv"), 3);
        let scan = LocalScanner::new(r, false).scan().unwrap();
        let names: Vec<_> = scan.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Show"]);
        assert_eq!(scan.files[0].children.len(), 1);
        assert_eq!(scan.files[0].size, 3);
    }

    #[test]
    fn missing_root_is_a_config_error() {
        let err = LocalScanner::new("/definitely/not/here", false)
            .scan()
            .unwrap_err();
        assert_eq!(err.class(), crate::ErrorClass::Config);
    }

    #[test]
    fn symlink_loops_are_skipped_not_followed_forever() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("a"), dir.path().join("a/loop")).unwrap();
        write(&dir.path().join("a/f"), 3);
        let scan = LocalScanner::new(dir.path(), false).scan().unwrap();
        assert_eq!(scan.files[0].size, 3);
        assert_eq!(scan.warnings.len(), 1, "{:?}", scan.warnings);
    }

    #[test]
    fn symlinked_folders_are_followed_like_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        write(&other.path().join("x"), 4);
        std::os::unix::fs::symlink(other.path(), dir.path().join("linked")).unwrap();
        let scan = LocalScanner::new(dir.path(), false).scan().unwrap();
        assert_eq!(scan.files[0].name, "linked");
        assert!(scan.files[0].is_dir);
        assert_eq!(scan.files[0].size, 4);
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Never more than the file's size, whatever the status file says.
        #[test]
        fn status_size_is_bounded(text in "(size=[0-9]{1,20}\n)?([0-9]{1,3}\\.(pos|limit)=[0-9]{1,20}\n|\\PC{0,10}\n){0,8}") {
            let total = text
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("size="))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            prop_assert!(pget_status_size(&text) <= total);
        }
    }
}

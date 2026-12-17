//! Transfer progress, measured from the local disk instead of lftp's output.

use seedsync_remote::LocalScanner;
use std::path::Path;

/// Bytes of `name` already on local disk, counting lftp temp names and
/// partial-download status files. 0 if nothing is there yet.
///
/// Blocking: call from a blocking thread.
pub fn local_bytes(local_dir: &Path, name: &str, use_temp_file: bool) -> u64 {
    LocalScanner::new(local_dir, use_temp_file)
        .scan_single(name)
        .ok()
        .flatten()
        .map_or(0, |f| f.size)
}

/// Free bytes for unprivileged users on the file system holding `path`.
pub fn free_bytes(path: &Path) -> std::io::Result<u64> {
    let st = rustix::fs::statvfs(path)?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}

/// Seconds left at `bytes_per_sec`, or `None` if not moving.
pub fn eta_secs(remaining: u64, bytes_per_sec: u64) -> Option<u64> {
    (bytes_per_sec > 0).then(|| remaining.div_ceil(bytes_per_sec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta() {
        assert_eq!(eta_secs(100, 0), None);
        assert_eq!(eta_secs(100, 30), Some(4));
        assert_eq!(eta_secs(0, 30), Some(0));
    }

    #[test]
    fn local_bytes_counts_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0; 10]).unwrap();
        std::fs::create_dir_all(dir.path().join("d/s")).unwrap();
        std::fs::write(dir.path().join("d/s/x"), vec![0; 7]).unwrap();
        std::fs::write(dir.path().join("t.mkv.lftp"), vec![0; 3]).unwrap();
        assert_eq!(local_bytes(dir.path(), "a.bin", false), 10);
        assert_eq!(local_bytes(dir.path(), "d", false), 7);
        assert_eq!(local_bytes(dir.path(), "t.mkv", true), 3);
        assert_eq!(local_bytes(dir.path(), "missing", false), 0);
    }

    #[test]
    fn free_space_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_bytes(dir.path()).unwrap() > 0);
    }
}

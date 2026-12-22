//! Where a download is written, and how a checked copy is put in place.
//!
//! SeedSync never writes over, cuts back or deletes anything in the download
//! folder that it didn't start itself (see `seedsync_transfer::partial`).
//! So when something of the same name is already there and isn't
//! SeedSync's, the item is downloaded into a hidden fetch folder next to
//! it, compared with the seedbox there, and only then moved into place.
//! Until that moment what was there before stays exactly as it was.

use seedsync_core::FETCH_DIR;
use seedsync_transfer::partial;
use std::io;
use std::path::{Path, PathBuf};

/// Where one download is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    /// The folder the engine writes `name` into.
    pub dir: PathBuf,
    /// True if that is the fetch folder, so the result is moved into the
    /// download folder once it checks out.
    pub staged: bool,
}

/// The fetch folder of a download folder.
pub(crate) fn fetch_dir(local_dir: &Path) -> PathBuf {
    local_dir.join(FETCH_DIR)
}

/// Decides where `name` is downloaded. Blocking (a few file checks).
pub(crate) fn place(local_dir: &Path, name: &str, is_dir: bool) -> Placement {
    let fetch = fetch_dir(local_dir);
    let already_fetching = partial::exists(&fetch, name);
    let in_the_way = partial::exists(local_dir, name) && !partial::owns(local_dir, name, is_dir);
    if already_fetching || in_the_way {
        Placement {
            dir: fetch,
            staged: true,
        }
    } else {
        Placement {
            dir: local_dir.to_owned(),
            staged: false,
        }
    }
}

/// A checked copy can't go where the seedbox has it.
fn clash(name: &str, rel: &Path, here_dir: bool) -> io::Error {
    let shown = if rel.as_os_str().is_empty() {
        name.to_owned()
    } else {
        format!("{name}/{}", rel.display())
    };
    let (here, there) = if here_dir {
        ("a folder", "a file")
    } else {
        ("a file", "a folder")
    };
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "'{shown}' is {here} here but {there} on the seedbox, so the checked download was kept in {FETCH_DIR} instead of replacing it"
        ),
    )
}

/// Every entry under `root` (itself first), relative to it, with whether it
/// is a folder. Links are listed as files and never followed.
fn walk(root: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let path = under(root, &rel);
        let is_dir = std::fs::symlink_metadata(&path)?.is_dir();
        if is_dir {
            for entry in std::fs::read_dir(&path)? {
                stack.push(rel.join(entry?.file_name()));
            }
        }
        out.push((rel, is_dir));
    }
    out.sort();
    Ok(out)
}

/// `root/rel`, or `root` itself for an empty `rel` (joining "" would add a
/// trailing slash, which a file can't have).
fn under(root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(rel)
    }
}

fn kind_at(path: &Path) -> Option<bool> {
    std::fs::symlink_metadata(path).ok().map(|m| m.is_dir())
}

/// Moves the checked copy of `name` from the fetch folder into
/// `local_dir`, replacing files of the same name (each one at once) and
/// keeping anything else that is there. Everything in the way is checked
/// first, so on a clash nothing is moved. Blocking.
pub(crate) fn swap_in(local_dir: &Path, name: &str) -> io::Result<()> {
    let fetch = fetch_dir(local_dir);
    let src = fetch.join(name);
    let dst = local_dir.join(name);
    let entries = walk(&src)?;
    for (rel, is_dir) in &entries {
        if let Some(here_dir) = kind_at(&under(&dst, rel))
            && here_dir != *is_dir
        {
            return Err(clash(name, rel, here_dir));
        }
    }
    for (rel, is_dir) in &entries {
        let (from, to) = (under(&src, rel), under(&dst, rel));
        if *is_dir {
            if kind_at(&to).is_none() {
                std::fs::create_dir(&to)?;
            }
        } else {
            std::fs::rename(&from, &to)?;
        }
    }
    if kind_at(&src) == Some(true) {
        // Only empty folders are left.
        std::fs::remove_dir_all(&src)?;
    }
    sync_dir(local_dir);
    finish(&fetch, name)?;
    Ok(())
}

/// Ends SeedSync's claim on `dir/name` once the download is checked (or
/// moved), and removes the fetch folder when nothing else is in it.
pub(crate) fn finish(dir: &Path, name: &str) -> io::Result<()> {
    partial::release(dir, name)?;
    if dir.file_name().is_some_and(|n| n == FETCH_DIR) {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

/// Removes files of a download that turned out wrong, with their resume
/// records, so the next try fetches them again. Only ever within a
/// download SeedSync owns (refused otherwise). Blocking.
pub(crate) fn discard(dir: &Path, name: &str, is_dir: bool, files: &[PathBuf]) -> io::Result<()> {
    if !partial::owns(dir, name, is_dir) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("'{name}' isn't SeedSync's own download, so nothing of it is deleted"),
        ));
    }
    for f in files {
        for p in [f.clone(), partial::status_path(f)] {
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Makes the finished download `dir/name` durable: every file's data, then
/// every folder, so a power cut after it is checked (and perhaps deleted on
/// the seedbox) can't lose it. lftp never syncs what it writes. Blocking.
pub(crate) fn flush(dir: &Path, name: &str) -> io::Result<()> {
    let root = dir.join(name);
    let entries = walk(&root)?;
    for (rel, is_dir) in &entries {
        let path = under(&root, rel);
        if !is_dir && std::fs::symlink_metadata(&path)?.is_file() {
            std::fs::File::open(&path)?.sync_all()?;
        }
    }
    for (rel, is_dir) in entries.iter().rev() {
        if *is_dir {
            std::fs::File::open(under(&root, rel))?.sync_all()?;
        }
    }
    sync_dir(dir);
    Ok(())
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::fs;

    #[test]
    fn flush_syncs_files_and_folders_and_skips_links() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        fs::create_dir_all(d.join("Show/Sub")).unwrap();
        fs::write(d.join("Show/a"), b"a").unwrap();
        fs::write(d.join("Show/Sub/b"), b"b").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/nonexistent", d.join("Show/link")).unwrap();
        fs::write(d.join("one"), b"1").unwrap();
        flush(d, "Show").unwrap();
        flush(d, "one").unwrap();
        assert!(flush(d, "missing").is_err());
    }

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }

    #[test]
    fn nothing_there_downloads_in_place() {
        let d = tempfile::tempdir().unwrap();
        assert!(!place(d.path(), "x", false).staged);
        assert!(!place(d.path(), "Show", true).staged);
    }

    #[test]
    fn something_else_there_is_fetched_beside_it() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("x"), "mine").unwrap();
        fs::create_dir(d.path().join("Show")).unwrap();
        let p = place(d.path(), "x", false);
        assert!(p.staged);
        assert_eq!(p.dir, d.path().join(FETCH_DIR));
        assert!(place(d.path(), "Show", true).staged);
        // Nothing was touched.
        assert_eq!(read(&d.path().join("x")), "mine");
    }

    #[test]
    fn seedsyncs_own_partial_is_resumed_in_place() {
        let d = tempfile::tempdir().unwrap();
        partial::claim(d.path(), "Show").unwrap();
        fs::create_dir(d.path().join("Show")).unwrap();
        assert!(!place(d.path(), "Show", true).staged);
        // A single file with lftp's record is SeedSync's too.
        fs::write(d.path().join("x"), "part").unwrap();
        fs::write(partial::status_path(&d.path().join("x")), "size=9\n").unwrap();
        assert!(!place(d.path(), "x", false).staged);
    }

    #[test]
    fn a_fetch_under_way_carries_on_there() {
        let d = tempfile::tempdir().unwrap();
        let fetch = fetch_dir(d.path());
        fs::create_dir_all(&fetch).unwrap();
        fs::write(fetch.join("x"), "part").unwrap();
        assert!(place(d.path(), "x", false).staged);
    }

    #[test]
    fn swap_replaces_matching_files_and_keeps_the_rest() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir_all(local.join("Show/Sub")).unwrap();
        fs::write(local.join("Show/e1"), "old").unwrap();
        fs::write(local.join("Show/notes.txt"), "user's").unwrap();
        let fetch = fetch_dir(local);
        partial::claim(&fetch, "Show").unwrap();
        fs::create_dir_all(fetch.join("Show/Sub/Deeper")).unwrap();
        fs::write(fetch.join("Show/e1"), "new").unwrap();
        fs::write(fetch.join("Show/Sub/Deeper/e2"), "two").unwrap();
        swap_in(local, "Show").unwrap();
        assert_eq!(read(&local.join("Show/e1")), "new");
        assert_eq!(read(&local.join("Show/Sub/Deeper/e2")), "two");
        assert_eq!(read(&local.join("Show/notes.txt")), "user's");
        assert!(!fetch.exists(), "the fetch folder is cleaned up");

        // A single file.
        fs::write(local.join("x"), "old").unwrap();
        fs::create_dir_all(&fetch).unwrap();
        partial::claim(&fetch, "x").unwrap();
        fs::write(fetch.join("x"), "new").unwrap();
        swap_in(local, "x").unwrap();
        assert_eq!(read(&local.join("x")), "new");
        assert!(!fetch.exists());
    }

    /// A swap cut off half-way (a crash between two renames) finishes on
    /// the next try: what was moved stays, the rest follows.
    #[test]
    fn an_interrupted_swap_finishes_on_the_next_try() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir_all(local.join("Show/Sub")).unwrap();
        fs::write(local.join("Show/e1"), "old1").unwrap();
        fs::write(local.join("Show/Sub/e2"), "old2").unwrap();
        let fetch = fetch_dir(local);
        partial::claim(&fetch, "Show").unwrap();
        fs::create_dir_all(fetch.join("Show/Sub")).unwrap();
        fs::write(fetch.join("Show/e1"), "new1").unwrap();
        fs::write(fetch.join("Show/Sub/e2"), "new2").unwrap();
        // The first rename happened, then the crash.
        fs::rename(fetch.join("Show/e1"), local.join("Show/e1")).unwrap();
        assert!(partial::owns(&fetch, "Show", true), "still SeedSync's");
        swap_in(local, "Show").unwrap();
        assert_eq!(read(&local.join("Show/e1")), "new1");
        assert_eq!(read(&local.join("Show/Sub/e2")), "new2");
        assert!(!fetch.exists());
    }

    #[test]
    fn a_clash_moves_nothing() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir_all(local.join("Show")).unwrap();
        fs::write(local.join("Show/e1"), "old").unwrap();
        // A file where the seedbox has a folder.
        fs::write(local.join("Show/Sub"), "user's file").unwrap();
        let fetch = fetch_dir(local);
        fs::create_dir_all(fetch.join("Show/Sub")).unwrap();
        fs::write(fetch.join("Show/e1"), "new").unwrap();
        fs::write(fetch.join("Show/Sub/e2"), "two").unwrap();
        let err = swap_in(local, "Show").unwrap_err();
        assert!(
            err.to_string().contains("'Show/Sub' is a file here"),
            "{err}"
        );
        assert_eq!(read(&local.join("Show/e1")), "old");
        assert_eq!(read(&local.join("Show/Sub")), "user's file");
        assert_eq!(read(&fetch.join("Show/e1")), "new");

        // A folder where the seedbox has a file.
        fs::create_dir(local.join("y")).unwrap();
        fs::write(fetch.join("y"), "new").unwrap();
        let err = swap_in(local, "y").unwrap_err();
        assert!(err.to_string().contains("'y' is a folder here"), "{err}");
        assert!(local.join("y").is_dir());
    }

    #[test]
    fn discard_only_touches_seedsyncs_own_downloads() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::write(local.join("x"), "user's").unwrap();
        let err = discard(local, "x", false, &[local.join("x")]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(read(&local.join("x")), "user's");

        partial::claim(local, "Show").unwrap();
        fs::create_dir(local.join("Show")).unwrap();
        let bad = local.join("Show/e1");
        fs::write(&bad, "wrong").unwrap();
        fs::write(partial::status_path(&bad), "size=5\n").unwrap();
        fs::write(local.join("Show/e2"), "right").unwrap();
        discard(local, "Show", true, std::slice::from_ref(&bad)).unwrap();
        assert!(!bad.exists());
        assert!(!partial::status_path(&bad).exists());
        assert_eq!(read(&local.join("Show/e2")), "right");
    }
}

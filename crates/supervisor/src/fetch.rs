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

/// Where the files a swap replaces are kept until the whole swap has
/// landed: inside the fetch folder, so the scans never show them.
const OLD_DIR: &str = ".seedsync-old";

/// Moves the checked copy of `name` from the fetch folder into
/// `local_dir`, replacing files of the same name and keeping anything else
/// that is there. Everything in the way is checked first, so on a clash
/// nothing is moved. Every file it replaces is kept until all files have
/// landed; if a move fails, the ones already made are taken back and the
/// originals are where they were. After a crash half-way, the kept
/// originals stay until the next swap of `name` lands. Blocking.
pub(crate) fn swap_in(local_dir: &Path, name: &str) -> io::Result<()> {
    swap_in_failing_at(local_dir, name, None)
}

/// One file placed by a swap: where it came from, where it went, which
/// file it is (so an undo never touches a file someone put there since),
/// and the kept original, if it replaced one.
struct Placed {
    from: PathBuf,
    to: PathBuf,
    id: FileId,
    kept: Option<PathBuf>,
}

fn swap_in_failing_at(local_dir: &Path, name: &str, fail_at: Option<usize>) -> io::Result<()> {
    let fetch = fetch_dir(local_dir);
    let src = fetch.join(name);
    let dst = local_dir.join(name);
    let old = fetch.join(OLD_DIR).join(name);
    let entries = walk(&src)?;
    for (rel, is_dir) in &entries {
        if let Some(here_dir) = kind_at(&under(&dst, rel))
            && here_dir != *is_dir
        {
            return Err(clash(name, rel, here_dir));
        }
    }
    let mut made_dirs = Vec::new();
    let mut placed: Vec<Placed> = Vec::new();
    let mut files = 0;
    let result = (|| -> io::Result<()> {
        for (rel, is_dir) in &entries {
            let (from, to) = (under(&src, rel), under(&dst, rel));
            if *is_dir {
                if kind_at(&to).is_none() {
                    std::fs::create_dir(&to)?;
                    made_dirs.push(to);
                }
                continue;
            }
            if fail_at == Some(files) {
                return Err(io::Error::other("injected failure"));
            }
            files += 1;
            let kept = if kind_at(&to).is_some() {
                Some(keep_original(&to, &under(&old, rel))?)
            } else {
                None
            };
            let id = file_id(&from)?;
            std::fs::rename(&from, &to)?;
            placed.push(Placed { from, to, id, kept });
        }
        Ok(())
    })();
    if let Err(e) = result {
        let undone = undo(&placed, &made_dirs);
        tracing::warn!(%name, error = %e, undone, "moving the checked download into place failed");
        return Err(if undone {
            e
        } else {
            io::Error::new(
                e.kind(),
                format!(
                    "{e}; some files could not be put back, and the originals are kept in {}",
                    old.display()
                ),
            )
        });
    }
    sync_dir(local_dir);
    // Everything landed: the originals can go.
    match kind_at(&old) {
        Some(true) => {
            let _ = std::fs::remove_dir_all(&old);
        }
        Some(false) => {
            let _ = std::fs::remove_file(&old);
        }
        None => {}
    }
    let _ = std::fs::remove_dir(fetch.join(OLD_DIR));
    if kind_at(&src) == Some(true) {
        // Only empty folders are left.
        std::fs::remove_dir_all(&src)?;
    }
    finish(&fetch, name)?;
    Ok(())
}

/// Keeps the file at `to` as `kept` before it is replaced: a second name
/// for it where the file system allows (it then stays in place until the
/// new file replaces it in one step), else moved aside. An original kept
/// by an earlier, interrupted swap is never replaced.
fn keep_original(to: &Path, kept: &Path) -> io::Result<PathBuf> {
    if kind_at(kept).is_some() {
        return Ok(kept.to_owned());
    }
    if let Some(parent) = kept.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::hard_link(to, kept).is_err() {
        std::fs::rename(to, kept)?;
    }
    if let Ok(f) = std::fs::File::open(kept.parent().unwrap_or(kept)) {
        let _ = f.sync_all();
    }
    Ok(kept.to_owned())
}

/// Device, inode and creation time: which file this is, even if a
/// deleted file's inode number is reused.
type FileId = (u64, u64, Option<std::time::SystemTime>);

fn file_id(p: &Path) -> io::Result<FileId> {
    let m = std::fs::symlink_metadata(p)?;
    let born = m.created().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((m.dev(), m.ino(), born))
    }
    #[cfg(not(unix))]
    {
        Ok((0, 0, born))
    }
}

/// Takes a failed swap back, newest move first: each placed file returns
/// to the fetch folder and its original to its place. A file that isn't
/// the one placed any more (someone changed it since) is left alone, and
/// so is its kept original. False if anything stayed.
fn undo(placed: &[Placed], made_dirs: &[PathBuf]) -> bool {
    let mut complete = true;
    for p in placed.iter().rev() {
        if file_id(&p.to).ok() != Some(p.id) {
            tracing::warn!(path = %p.to.display(), "changed since it was moved in; left as it is");
            complete = false;
            continue;
        }
        let back = std::fs::rename(&p.to, &p.from);
        let restored = match (&back, &p.kept) {
            (Ok(()), Some(kept)) => std::fs::rename(kept, &p.to),
            (r, _) => r
                .as_ref()
                .map(|_| ())
                .map_err(|e| io::Error::new(e.kind(), e.to_string())),
        };
        if let Err(e) = restored {
            tracing::error!(path = %p.to.display(), error = %e, "could not take a move back");
            complete = false;
        }
    }
    for d in made_dirs.iter().rev() {
        let _ = std::fs::remove_dir(d);
    }
    complete
}

/// Lets go of SeedSync's copy of `name` in the fetch folder (one that
/// mustn't replace what is in `local_dir`), with its resume records, and
/// ends the claim. Only SeedSync's own copy is ever removed. Blocking.
pub(crate) fn drop_staged(local_dir: &Path, name: &str) -> io::Result<()> {
    let fetch = fetch_dir(local_dir);
    let staged = fetch.join(name);
    let is_dir = kind_at(&staged) == Some(true);
    if kind_at(&staged).is_some() && !partial::owns(&fetch, name, is_dir) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("'{name}' in {FETCH_DIR} isn't SeedSync's own download, so it is left"),
        ));
    }
    match kind_at(&staged) {
        Some(true) => std::fs::remove_dir_all(&staged)?,
        Some(false) => std::fs::remove_file(&staged)?,
        None => {}
    }
    for p in [partial::status_path(&staged)] {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    finish(&fetch, name)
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

    /// dot's review: a failure half-way through a swap must not cost the
    /// user their old files. The moves made are taken back, the originals
    /// are where they were, and the checked copy stays in the fetch folder.
    #[test]
    fn a_swap_that_fails_half_way_is_taken_back() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir_all(local.join("Show")).unwrap();
        fs::write(local.join("Show/e1"), "old1").unwrap();
        fs::write(local.join("Show/e2"), "old2").unwrap();
        let fetch = fetch_dir(local);
        partial::claim(&fetch, "Show").unwrap();
        fs::create_dir_all(fetch.join("Show/New")).unwrap();
        fs::write(fetch.join("Show/e1"), "new1").unwrap();
        fs::write(fetch.join("Show/e2"), "new2").unwrap();
        fs::write(fetch.join("Show/New/e3"), "new3").unwrap();
        // Fails on the third file, after two have moved.
        assert!(swap_in_failing_at(local, "Show", Some(2)).is_err());
        assert_eq!(read(&local.join("Show/e1")), "old1");
        assert_eq!(read(&local.join("Show/e2")), "old2");
        assert!(!local.join("Show/New").exists(), "folders it made are gone");
        assert_eq!(read(&fetch.join("Show/e1")), "new1");
        assert_eq!(read(&fetch.join("Show/New/e3")), "new3");
        assert!(
            partial::owns(&fetch, "Show", true),
            "still SeedSync's to retry"
        );
        // The next try lands, and only then are the originals let go.
        swap_in(local, "Show").unwrap();
        assert_eq!(read(&local.join("Show/e1")), "new1");
        assert_eq!(read(&local.join("Show/New/e3")), "new3");
        assert!(!fetch.exists());
    }

    /// An undo never throws away a file someone changed since it was
    /// moved in; that file and the kept original both stay.
    #[test]
    fn an_undo_leaves_a_file_changed_since() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::create_dir_all(local.join("Show")).unwrap();
        fs::write(local.join("Show/e1"), "old1").unwrap();
        let fetch = fetch_dir(local);
        fs::create_dir_all(fetch.join("Show")).unwrap();
        fs::write(fetch.join("Show/e1"), "new1").unwrap();
        fs::write(fetch.join("Show/e2"), "new2").unwrap();
        let placed = vec![Placed {
            from: fetch.join("Show/e1"),
            to: local.join("Show/e1"),
            id: file_id(&fetch.join("Show/e1")).unwrap(),
            kept: Some(
                keep_original(&local.join("Show/e1"), &fetch.join(".seedsync-old/Show/e1"))
                    .unwrap(),
            ),
        }];
        fs::rename(fetch.join("Show/e1"), local.join("Show/e1")).unwrap();
        // Someone replaces it before the undo.
        fs::remove_file(local.join("Show/e1")).unwrap();
        fs::write(local.join("Show/e1"), "theirs").unwrap();
        assert!(!undo(&placed, &[]));
        assert_eq!(read(&local.join("Show/e1")), "theirs");
        assert_eq!(read(&fetch.join(".seedsync-old/Show/e1")), "old1");
    }

    /// After a crash half-way, the kept original isn't overwritten by the
    /// next swap's copy of the (already new) file there.
    #[test]
    fn a_kept_original_survives_a_second_swap() {
        let d = tempfile::tempdir().unwrap();
        let local = d.path();
        fs::write(local.join("x"), "new").unwrap();
        let kept = d.path().join("k/x");
        fs::create_dir_all(d.path().join("k")).unwrap();
        fs::write(&kept, "old").unwrap();
        keep_original(&local.join("x"), &kept).unwrap();
        assert_eq!(read(&kept), "old");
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

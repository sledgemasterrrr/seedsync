//! Links in an extracted tree that point outside it.
//!
//! 7-Zip skips such links itself, GNU tar keeps them as they are. A link to
//! `/etc/passwd` or `../../other` in the download folder writes nothing by
//! itself, but whatever opens it later (a media server, a file share, a
//! delete script) ends up outside the folder. SeedSync leaves those links
//! out and keeps the rest of the archive.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// Links followed for one link before calling it a loop (Linux's limit).
const MAX_FOLLOWED: u32 = 40;

/// Removes every symbolic link under `root` that would lead outside `dest`
/// once the tree is moved there, and returns their paths relative to `root`,
/// sorted.
pub(crate) fn remove_outward_links(root: &Path, dest: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut outward = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        for entry in std::fs::read_dir(root.join(&rel_dir))? {
            let entry = entry?;
            let rel = rel_dir.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(rel);
            } else if kind.is_symlink() && !stays_inside(root, dest, &rel)? {
                outward.push(rel);
            }
        }
    }
    // Only once all are judged: links can lead through each other.
    for rel in &outward {
        std::fs::remove_file(root.join(rel))?;
    }
    outward.sort();
    Ok(outward)
}

/// Follows the link at `rel` one step at a time, through any other links on
/// the way, without ever leaving `root`. What isn't in `root` is looked up in
/// `dest`, where the tree will be merged in: a link already there can lead
/// anywhere. (Links from other archives of the batch can't: each of them
/// stays inside by the same rule.)
///
/// Counted as leading outside: absolute targets (they name a place on the
/// machine that made the archive), loops, and `..` after a part that isn't
/// a folder in `root`. That last one can't be judged: another archive of the
/// batch may still put a link there.
fn stays_inside(root: &Path, dest: &Path, rel: &Path) -> std::io::Result<bool> {
    let mut todo: VecDeque<Step> = VecDeque::new();
    if !queue_first(&mut todo, rel) {
        return Ok(false);
    }
    let mut at = PathBuf::new();
    let mut depth = 0u32;
    let mut followed = 0;
    // Past a part that isn't a folder in `root`.
    let mut beyond = false;
    while let Some(step) = todo.pop_front() {
        let name = match step {
            Step::Up if beyond || depth == 0 => return Ok(false),
            Step::Up => {
                at.pop();
                depth -= 1;
                continue;
            }
            Step::Into(name) => name,
        };
        at.push(name);
        depth += 1;
        let mut found = if beyond { None } else { look(&root.join(&at))? };
        if !found.as_ref().is_some_and(|(kind, _)| !kind.is_file()) {
            beyond = true;
        }
        if found.is_none() {
            found = look(&dest.join(&at))?;
        }
        if let Some((kind, path)) = found
            && kind.is_symlink()
        {
            followed += 1;
            if followed > MAX_FOLLOWED || !queue_first(&mut todo, &std::fs::read_link(&path)?) {
                return Ok(false);
            }
            at.pop();
            depth -= 1;
        }
    }
    Ok(true)
}

/// What is at `path` (a link itself, not what it points to), if anything.
fn look(path: &Path) -> std::io::Result<Option<(std::fs::FileType, PathBuf)>> {
    use std::io::ErrorKind;
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok(Some((m.file_type(), path.to_path_buf()))),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

enum Step {
    Up,
    Into(OsString),
}

/// Puts the parts of `path` in front of `todo`. False if it is absolute.
fn queue_first(todo: &mut VecDeque<Step>, path: &Path) -> bool {
    for part in path.components().rev() {
        todo.push_front(match part {
            Component::Normal(n) => Step::Into(n.to_owned()),
            Component::ParentDir => Step::Up,
            Component::CurDir => continue,
            Component::RootDir | Component::Prefix(_) => return false,
        });
    }
    true
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_links_that_lead_outside_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        std::fs::create_dir_all(r.join("p/q")).unwrap();
        std::fs::write(r.join("p/file"), b"x").unwrap();
        let keep = [
            ("lib.so", "p/file"),
            ("p/q/up", "../file"),
            ("p/q/root", "../.."),
            ("p/q/chain", "root/lib.so"),
            ("p/round", "q/../file"),
            ("dangling", "p/not-here/deeper"),
            ("here", "."),
        ];
        let drop = [
            ("abs", "/etc/hostname"),
            ("rel", "../outside"),
            ("p/q/far", "../../../outside"),
            ("through-abs", "abs/x"),
            // Reads as p/q/secret, but "root" leads to the top.
            ("p/q/sneaky", "root/../secret"),
            ("unknown", "not-here/../file"),
            ("past-file", "p/file/../file"),
            ("loop-a", "loop-b"),
            ("loop-b", "loop-a"),
        ];
        for (link, target) in keep.iter().chain(&drop) {
            symlink(target, r.join(link)).unwrap();
        }
        let mut expected: Vec<PathBuf> = drop.iter().map(|(l, _)| l.into()).collect();
        expected.sort();
        let dest = tempfile::tempdir().unwrap();
        assert_eq!(remove_outward_links(r, dest.path()).unwrap(), expected);
        for (link, _) in keep {
            assert!(r.join(link).is_symlink(), "{link} must stay");
        }
        for (link, _) in drop {
            assert!(!r.join(link).is_symlink(), "{link} must go");
        }
        assert_eq!(std::fs::read(r.join("p/file")).unwrap(), b"x");
    }

    /// Links already in the output folder count: the tree is merged there.
    #[test]
    fn links_through_the_output_folder_are_checked_too() {
        let (root, dest) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (r, d) = (root.path(), dest.path());
        std::fs::create_dir(d.join("real")).unwrap();
        symlink("/mnt/other", d.join("movies")).unwrap();
        symlink("/mnt/other", d.join("real/deep")).unwrap();
        symlink("real", d.join("alias")).unwrap();
        symlink("movies/film", r.join("a-out")).unwrap();
        symlink("real/deep/x", r.join("b-out")).unwrap();
        symlink("alias/deep", r.join("c-out")).unwrap();
        symlink("real/file", r.join("d-in")).unwrap();
        symlink("alias/file", r.join("e-in")).unwrap();
        let expected: Vec<PathBuf> = ["a-out", "b-out", "c-out"].map(PathBuf::from).into();
        assert_eq!(remove_outward_links(r, d).unwrap(), expected);
    }
}

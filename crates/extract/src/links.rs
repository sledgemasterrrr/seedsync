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

/// Removes every symbolic link under `root` that leads outside it, and
/// returns their paths relative to `root`, sorted.
pub(crate) fn remove_outward_links(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut outward = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        for entry in std::fs::read_dir(root.join(&rel_dir))? {
            let entry = entry?;
            let rel = rel_dir.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(rel);
            } else if kind.is_symlink() && !stays_inside(root, &rel)? {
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
/// the way, without ever leaving `root`.
///
/// Counted as leading outside: absolute targets (they name a place on the
/// machine that made the archive), loops, and `..` after a part that isn't
/// a folder here. That last one can't be judged: the part may turn out to be
/// a link once the tree is merged with what is already in the output folder.
fn stays_inside(root: &Path, rel: &Path) -> std::io::Result<bool> {
    let mut todo: VecDeque<Step> = VecDeque::new();
    if !queue_first(&mut todo, rel) {
        return Ok(false);
    }
    let mut at = PathBuf::new();
    let mut depth = 0u32;
    let mut followed = 0;
    let mut below_nothing = false;
    while let Some(step) = todo.pop_front() {
        let name = match step {
            Step::Up if below_nothing || depth == 0 => return Ok(false),
            Step::Up => {
                at.pop();
                depth -= 1;
                continue;
            }
            Step::Into(_) if below_nothing => continue,
            Step::Into(name) => name,
        };
        at.push(name);
        depth += 1;
        let path = root.join(&at);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {}
            Ok(m) if m.is_symlink() => {
                followed += 1;
                if followed > MAX_FOLLOWED || !queue_first(&mut todo, &std::fs::read_link(&path)?) {
                    return Ok(false);
                }
                at.pop();
                depth -= 1;
            }
            Ok(_) => below_nothing = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => below_nothing = true,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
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
        assert_eq!(remove_outward_links(r).unwrap(), expected);
        for (link, _) in keep {
            assert!(r.join(link).is_symlink(), "{link} must stay");
        }
        for (link, _) in drop {
            assert!(!r.join(link).is_symlink(), "{link} must go");
        }
        assert_eq!(std::fs::read(r.join("p/file")).unwrap(), b"x");
    }
}

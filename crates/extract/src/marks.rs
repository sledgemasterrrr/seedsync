//! Telling whether something in the output folder is still what was put
//! there, before an undo takes it away again.

use std::collections::HashMap;
use std::io::Result;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What tells whether an entry is still the one that was extracted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Mark {
    Folder,
    File {
        size: u64,
        modified: Option<SystemTime>,
        inode: Option<Inode>,
    },
    Link(PathBuf),
    Other,
}

/// A file's number on its disk and when anything about it last changed,
/// which programs can't set. Only known on local disks: network shares and
/// FUSE can give one file different answers from one moment to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Inode {
    number: u64,
    changed: (i64, i64),
}

/// The marks of a tree, by path below its top (the top itself is "").
pub(crate) type Marks = HashMap<PathBuf, Mark>;

pub(crate) fn mark(path: &Path) -> Result<Marks> {
    fn walk(path: &Path, rel: PathBuf, local: bool, marks: &mut Marks) -> Result<()> {
        let mark = mark_one(path, local)?;
        if mark == Mark::Folder {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                walk(&entry.path(), rel.join(entry.file_name()), local, marks)?;
            }
        }
        marks.insert(rel, mark);
        Ok(())
    }
    let mut marks = Marks::new();
    let local = path.parent().is_some_and(on_local_disk);
    walk(path, PathBuf::new(), local, &mut marks)?;
    Ok(marks)
}

fn mark_one(path: &Path, local: bool) -> Result<Mark> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(if meta.is_dir() {
        Mark::Folder
    } else if meta.is_file() {
        Mark::File {
            size: meta.len(),
            modified: meta.modified().ok(),
            inode: if local { inode(&meta) } else { None },
        }
    } else if meta.is_symlink() {
        Mark::Link(std::fs::read_link(path)?)
    } else {
        Mark::Other
    })
}

#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
fn inode(meta: &std::fs::Metadata) -> Option<Inode> {
    use std::os::unix::fs::MetadataExt;
    Some(Inode {
        number: meta.ino(),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

#[cfg(not(unix))]
fn inode(_: &std::fs::Metadata) -> Option<Inode> {
    None
}

/// Moving a file counts as a change to it (not to what is in a moved
/// folder), so its mark needs the time after the move.
pub(crate) fn note_move(marks: &mut Marks, to: &Path) {
    let Some(Mark::File { inode: Some(i), .. }) = marks.get_mut(Path::new("")) else {
        return;
    };
    if let Ok(meta) = std::fs::symlink_metadata(to)
        && let Some(now) = inode(&meta)
        && now.number == i.number
    {
        i.changed = now.changed;
    }
}

/// True on the usual local file systems.
#[cfg(target_os = "linux")]
pub(crate) fn on_local_disk(path: &Path) -> bool {
    // ext4, XFS, Btrfs, ZFS, F2FS, tmpfs, overlayfs (statfs(2)).
    const LOCAL: [u64; 7] = [
        0xEF53,
        0x5846_5342,
        0x9123_683E,
        0x2FC1_2FC1,
        0xF2F5_2010,
        0x0102_1994,
        0x794C_7630,
    ];
    rustix::fs::statfs(path).is_ok_and(|s| {
        // Its type differs by architecture; the numbers are 32 bits.
        #[allow(clippy::cast_sign_loss, clippy::unnecessary_cast)]
        let kind = s.f_type as u64 & 0xFFFF_FFFF;
        LOCAL.contains(&kind)
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn on_local_disk(_: &Path) -> bool {
    false
}

/// True if everything at `path` is still as in `marks`. Things missing since
/// don't matter. `moved`: the top was just moved, so its change time says
/// nothing.
pub(crate) fn ours(path: &Path, marks: &Marks, moved: bool) -> Result<bool> {
    let mut now = mark(path)?;
    if moved
        && let Some(Mark::File { inode: Some(i), .. }) = now.get_mut(Path::new(""))
        && let Some(Mark::File {
            inode: Some(was), ..
        }) = marks.get(Path::new(""))
    {
        i.changed = was.changed;
    }
    Ok(now.iter().all(|(below, m)| marks.get(below) == Some(m)))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn edits_additions_and_replacements_are_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join("Show");
        std::fs::create_dir_all(top.join("in")).unwrap();
        for f in ["a", "in/b", "gone"] {
            std::fs::write(top.join(f), b"new").unwrap();
        }
        let marks = mark(&top).unwrap();
        assert!(ours(&top, &marks, false).unwrap());
        std::fs::remove_file(top.join("gone")).unwrap();
        assert!(ours(&top, &marks, false).unwrap());
        std::fs::write(top.join("in/added"), b"x").unwrap();
        assert!(!ours(&top, &marks, false).unwrap());
        std::fs::remove_file(top.join("in/added")).unwrap();
        assert!(ours(&top, &marks, false).unwrap());
        std::fs::write(top.join("in/b"), b"longer").unwrap();
        assert!(!ours(&top, &marks, false).unwrap());
    }

    /// Same size, and the modification time set back: on a local disk the
    /// change time still tells.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_edit_that_hides_its_time_is_noticed_on_a_local_disk() {
        let dir = tempfile::tempdir().unwrap();
        if !on_local_disk(dir.path()) {
            eprintln!("skipping: the temp folder isn't on a known local disk");
            return;
        }
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::write(&from, b"new").unwrap();
        let time = std::fs::metadata(&from).unwrap().modified().unwrap();
        let mut marks = mark(&from).unwrap();
        std::fs::rename(&from, &to).unwrap();
        note_move(&mut marks, &to);
        assert!(ours(&to, &marks, false).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&to, b"me!").unwrap();
        let f = std::fs::File::options().write(true).open(&to).unwrap();
        f.set_modified(time).unwrap();
        assert!(!ours(&to, &marks, false).unwrap());
    }
}

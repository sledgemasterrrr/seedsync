//! Moving files into place so that it can be undone.
//!
//! Every move is written down. If one fails, or SeedSync is told to stop
//! halfway, they are taken back in reverse order and the output folder is as
//! it was. Files that get replaced are kept in a backup folder until
//! everything has landed.

use crate::staging::{self, remove_tree};
use std::collections::HashMap;
use std::io::{Error, ErrorKind, Result, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

enum Step {
    /// `from` in the staging folder went to `to`. `marks` is what it was.
    Placed {
        from: PathBuf,
        to: PathBuf,
        marks: Marks,
    },
    /// `original` is kept as `backup`. Until `gone`, it is also still in
    /// its own place.
    Saved {
        backup: PathBuf,
        original: PathBuf,
        gone: bool,
    },
}

/// The file in a backup folder that says where its files belong.
const LIST: &str = "original-names.txt";

/// The moves of one extraction.
#[derive(Default)]
pub(crate) struct Moves {
    done: Vec<Step>,
    /// Output folder and the backup folder made in it.
    backups: Vec<(PathBuf, PathBuf)>,
    saved: u32,
}

impl Moves {
    /// Moves `from` to `to`, where nothing may be yet.
    pub fn place(&mut self, from: &Path, to: &Path) -> Result<()> {
        let marks = mark(from)?;
        rename_new(from, to)?;
        self.placed(from, to, marks);
        Ok(())
    }

    /// Moves `from` over the different entry at `to`, which is kept in a
    /// backup folder in `out_dir`.
    pub fn replace(&mut self, from: &Path, to: &Path, out_dir: &Path) -> Result<()> {
        let marks = mark(from)?;
        let folder = self.backup_folder(out_dir)?;
        let number = self.saved.to_string();
        self.saved += 1;
        // Before anything moves, so a crash never leaves a file nobody
        // knows the place of.
        let original = to.strip_prefix(out_dir).unwrap_or(to);
        let mut list = std::fs::File::options()
            .create(true)
            .append(true)
            .open(folder.join(LIST))?;
        list.write_all(format!("{number} = {original:?}\n").as_bytes())?;
        list.sync_data()?;
        let backup = folder.join(number);
        let both_files =
            std::fs::symlink_metadata(from)?.is_file() && std::fs::symlink_metadata(to)?.is_file();
        if both_files && std::fs::hard_link(to, &backup).is_ok() {
            // The new file takes the old one's place in one step, so even a
            // power cut leaves one of the two there.
            self.saved(backup, to, false);
            std::fs::rename(from, to)?;
            if let Some(Step::Saved { gone, .. }) = self.done.last_mut() {
                *gone = true;
            }
        } else {
            rename_new(to, &backup)?;
            self.saved(backup, to, true);
            rename_new(from, to)?;
        }
        self.placed(from, to, marks);
        Ok(())
    }

    /// Everything landed: the replaced files can go.
    pub fn finish(self) {
        for (_, dir) in self.backups {
            remove_tree(&dir);
        }
    }

    /// Takes every move back. False if something couldn't be, or was changed
    /// by someone else since and stays; the backup folders are then kept, so
    /// nothing is lost.
    pub fn undo(self) -> bool {
        let mut complete = true;
        for step in self.done.into_iter().rev() {
            let (what, result) = match step {
                Step::Placed { from, to, marks } => {
                    let r = take_back(&from, &to, Path::new(""), &marks);
                    (to, r)
                }
                Step::Saved {
                    backup,
                    original,
                    gone,
                } => {
                    let r = if gone {
                        rename_new(&backup, &original)
                    } else {
                        std::fs::remove_file(&backup)
                    };
                    (original, r)
                }
            };
            if let Err(e) = result {
                complete = false;
                tracing::error!(path = %what.display(), error = %e, "could not undo a move");
            }
        }
        for (_, dir) in self.backups {
            if complete {
                remove_tree(&dir);
            } else {
                tracing::error!(path = %dir.display(), "replaced files are kept here");
            }
        }
        complete
    }

    fn placed(&mut self, from: &Path, to: &Path, marks: Marks) {
        self.done.push(Step::Placed {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            marks,
        });
    }

    fn saved(&mut self, backup: PathBuf, original: &Path, gone: bool) {
        self.done.push(Step::Saved {
            backup,
            original: original.to_path_buf(),
            gone,
        });
    }

    fn backup_folder(&mut self, out_dir: &Path) -> Result<PathBuf> {
        if let Some((_, dir)) = self.backups.iter().find(|(o, _)| o == out_dir) {
            return Ok(dir.clone());
        }
        let dir = staging::make_backup(out_dir)?;
        self.backups.push((out_dir.to_path_buf(), dir.clone()));
        Ok(dir)
    }
}

/// What tells whether an entry is still the one that was extracted.
#[derive(Debug, PartialEq, Eq)]
enum Mark {
    Folder,
    /// Size and modification time.
    File(u64, Option<SystemTime>),
    Link(PathBuf),
    Other,
}

/// The marks of a tree, by path below its top (the top itself is "").
type Marks = HashMap<PathBuf, Mark>;

fn mark(path: &Path) -> Result<Marks> {
    fn walk(path: &Path, rel: PathBuf, marks: &mut Marks) -> Result<()> {
        let mark = mark_one(path)?;
        if mark == Mark::Folder {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                walk(&entry.path(), rel.join(entry.file_name()), marks)?;
            }
        }
        marks.insert(rel, mark);
        Ok(())
    }
    let mut marks = Marks::new();
    walk(path, PathBuf::new(), &mut marks)?;
    Ok(marks)
}

fn mark_one(path: &Path) -> Result<Mark> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(if meta.is_dir() {
        Mark::Folder
    } else if meta.is_file() {
        Mark::File(meta.len(), meta.modified().ok())
    } else if meta.is_symlink() {
        Mark::Link(std::fs::read_link(path)?)
    } else {
        Mark::Other
    })
}

/// Moves `to` back to `from` (staging, which is deleted next), but only what
/// is still as it was extracted. Anything someone added or changed since
/// stays where it is, and makes this an error. `rel` is where in `marks`
/// these two are.
fn take_back(from: &Path, to: &Path, rel: &Path, marks: &Marks) -> Result<()> {
    let ours = |path: &Path| -> Result<bool> {
        let now = mark(path)?;
        Ok(now
            .iter()
            .all(|(below, m)| marks.get(&join(rel, below)) == Some(m)))
    };
    match ours(to) {
        Ok(true) => {
            rename_new(to, from)?;
            // Again, now that its place in the output folder is out of
            // reach: it can have changed just before the move.
            if ours(from)? {
                return Ok(());
            }
            rename_new(from, to)?;
        }
        Ok(false) => {}
        // Someone already removed it.
        Err(e) if e.kind() == ErrorKind::NotFound && !exists(to)? => return Ok(()),
        Err(e) => return Err(e),
    }
    let changed = || Error::other("it was changed by something else in the meantime, so it stays");
    if mark_one(to)? != Mark::Folder || marks.get(rel) != Some(&Mark::Folder) {
        return Err(changed());
    }
    // Something in this folder isn't ours. The rest still goes back.
    std::fs::create_dir(from)?;
    let mut result = Err(changed());
    for entry in std::fs::read_dir(to)?.collect::<Result<Vec<_>>>()? {
        let name = entry.file_name();
        let rel = join(rel, Path::new(&name));
        if marks.contains_key(&rel)
            && let Err(e) = take_back(&from.join(&name), &entry.path(), &rel, marks)
        {
            result = Err(e);
        }
    }
    result
}

/// `join`, without the slash at the end for an empty `below`.
fn join(rel: &Path, below: &Path) -> PathBuf {
    if below.as_os_str().is_empty() {
        rel.to_path_buf()
    } else {
        rel.join(below)
    }
}

fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Renames, but never over something that is already at `to`. In one step
/// where the disk can do that, so a file that appears at the last moment is
/// safe too.
fn rename_new(from: &Path, to: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use rustix::io::Errno;
        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            // Not every file system knows the flag (NFS, some FUSE ones).
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {}
            other => return other.map_err(Error::from),
        }
    }
    rename_new_by_link(from, to)
}

/// [`rename_new`] for file systems without a rename that refuses to replace.
fn rename_new_by_link(from: &Path, to: &Path) -> Result<()> {
    if !std::fs::symlink_metadata(from)?.is_dir() {
        // Making a link refuses to replace, too.
        match std::fs::hard_link(from, to) {
            Ok(()) => {
                return std::fs::remove_file(from).inspect_err(|_| {
                    let _ = std::fs::remove_file(to);
                });
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(e),
            // No links here either.
            Err(_) => {}
        }
    }
    // Two steps, the best such a disk (FAT over some FUSE drivers) allows:
    // a file that appears right between them is replaced. A folder can only
    // ever replace an empty folder.
    if exists(to)? {
        return Err(Error::new(
            ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        ));
    }
    std::fs::rename(from, to)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_file_that_appeared_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (new, there) = (dir.path().join("new"), dir.path().join("there"));
        std::fs::write(&there, b"mine").unwrap();
        for rename in [rename_new, rename_new_by_link] {
            std::fs::write(&new, b"new").unwrap();
            let e = rename(&new, &there).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&there).unwrap(), b"mine");
            assert_eq!(std::fs::read(&new).unwrap(), b"new");
            let free = dir.path().join("free");
            rename(&new, &free).unwrap();
            assert!(!new.exists());
            std::fs::remove_file(free).unwrap();
        }
    }

    /// Someone edits, replaces, adds to or removes published files before
    /// the undo: their versions stay, ours go.
    #[test]
    fn an_undo_leaves_what_others_changed() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let staged = out.join("staged");
        let write = |p: PathBuf, text: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        for f in [
            "edited",
            "replaced",
            "removed",
            "ours",
            "Show/ours",
            "Show/in/edited",
        ] {
            write(staged.join(f), "new");
        }
        write(staged.join("Clean/x"), "new");
        write(out.join("old"), "old");
        write(staged.join("old"), "new");
        // Extracted files carry the archive's times.
        let past = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        for f in ["edited", "replaced", "Show/in/edited", "old"] {
            let f = std::fs::File::options().write(true).open(staged.join(f));
            f.unwrap().set_modified(past).unwrap();
        }
        let mut moves = Moves::default();
        for f in ["edited", "replaced", "removed", "ours", "Show", "Clean"] {
            moves.place(&staged.join(f), &out.join(f)).unwrap();
        }
        moves
            .replace(&staged.join("old"), &out.join("old"), out)
            .unwrap();
        let backup = moves.backups[0].1.clone();

        // The same size, so only the time tells.
        write(out.join("edited"), "me1");
        std::fs::remove_file(out.join("replaced")).unwrap();
        write(out.join("replaced"), "me2");
        std::fs::remove_file(out.join("removed")).unwrap();
        write(out.join("Show/in/edited"), "me3");
        write(out.join("Show/added"), "me4");
        write(out.join("old"), "me5");

        assert!(!moves.undo());
        let read = |f: &str| std::fs::read_to_string(out.join(f)).unwrap();
        assert_eq!(read("edited"), "me1");
        assert_eq!(read("replaced"), "me2");
        assert_eq!(read("Show/in/edited"), "me3");
        assert_eq!(read("Show/added"), "me4");
        assert_eq!(read("old"), "me5");
        for gone in ["removed", "ours", "Show/ours", "Clean"] {
            assert!(!out.join(gone).exists(), "{gone}");
        }
        // The version before the extraction is kept too, with its name.
        assert_eq!(std::fs::read_to_string(backup.join("0")).unwrap(), "old");
        let list = std::fs::read_to_string(backup.join(LIST)).unwrap();
        assert_eq!(list, "0 = \"old\"\n");
    }

    /// Something in the way of the undo: the replaced file must survive.
    #[test]
    fn an_undo_that_cannot_finish_keeps_the_replaced_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        std::fs::create_dir(out.join("staged")).unwrap();
        std::fs::write(out.join("staged/x"), b"new").unwrap();
        std::fs::write(out.join("x"), b"old").unwrap();
        let mut moves = Moves::default();
        moves
            .replace(&out.join("staged/x"), &out.join("x"), out)
            .unwrap();
        assert_eq!(std::fs::read(out.join("x")).unwrap(), b"new");
        let backup = moves.backups[0].1.clone();
        // The staging folder is gone, so the new file can't go back.
        std::fs::remove_dir(out.join("staged")).unwrap();
        assert!(!moves.undo());
        assert_eq!(std::fs::read(backup.join("0")).unwrap(), b"old");
    }
}

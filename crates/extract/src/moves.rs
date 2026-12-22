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
    /// Runs between taking something back and checking it again.
    #[cfg(test)]
    in_between: Option<InBetween>,
}

#[cfg(test)]
type InBetween = Box<dyn Fn(&Path, &Path) -> Result<()>>;

impl Moves {
    /// Moves `from` to `to`, where nothing may be yet.
    pub fn place(&mut self, from: &Path, to: &Path) -> Result<()> {
        let mut marks = mark(from)?;
        rename_new(from, to)?;
        note_move(&mut marks, to);
        self.placed(from, to, marks);
        Ok(())
    }

    /// Moves `from` over the different entry at `to`, which is kept in a
    /// backup folder in `out_dir`.
    pub fn replace(&mut self, from: &Path, to: &Path, out_dir: &Path) -> Result<()> {
        let mut marks = mark(from)?;
        let folder = self.backup_folder(out_dir)?;
        let number = self.saved.to_string();
        self.saved += 1;
        // Before anything moves, so a crash never leaves a file nobody
        // knows the place of.
        note_original(&folder, Path::new(&number), to, out_dir)?;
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
        note_move(&mut marks, to);
        self.placed(from, to, marks);
        Ok(())
    }

    /// Everything landed: the replaced files can go.
    pub fn finish(self) {
        for (_, dir) in self.backups {
            remove_tree(&dir);
        }
    }

    /// Takes every move back and removes the `staging` folders they came
    /// from. False if something couldn't be taken back, or was changed by
    /// someone else since and stays. Replaced files are then kept in their
    /// backup folders, and so is a staging folder that ended up with
    /// something not surely ours.
    pub fn undo(self, staging: &[PathBuf]) -> bool {
        // What is taken back goes to folders no clean-up touches, so even a
        // crash halfway can't cost a file someone changed.
        let folders: Vec<(PathBuf, PathBuf)> = staging
            .iter()
            .map(|dir| {
                let now = staging::protect(dir).unwrap_or_else(|e| {
                    tracing::warn!(path = %dir.display(), error = %e, "could not protect a work folder");
                    dir.clone()
                });
                (dir.clone(), now)
            })
            .collect();
        let mut undo = Undo {
            stranded: Vec::new(),
            #[cfg(test)]
            in_between: self.in_between,
        };
        let mut complete = true;
        for step in self.done.into_iter().rev() {
            let (what, result) = match step {
                Step::Placed { from, to, marks } => {
                    let from = folders
                        .iter()
                        .find_map(|(was, now)| Some(now.join(from.strip_prefix(was).ok()?)))
                        .unwrap_or(from);
                    let r = undo.take_back(&from, &to, Path::new(""), &marks);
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
        for (was, dir) in folders {
            let mut keep = false;
            for (at, original) in &undo.stranded {
                let Ok(name) = at.strip_prefix(&dir) else {
                    continue;
                };
                keep = true;
                tracing::error!(
                    path = %at.display(), original = %original.display(),
                    "a file that may be someone else's is kept here"
                );
                let out_dir = was.parent().unwrap_or(&was);
                if let Err(e) = note_original(&dir, name, original, out_dir) {
                    tracing::error!(path = %dir.display(), error = %e, "could not write the list");
                }
            }
            if !keep {
                remove_tree(&dir);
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

/// Adds a line to the list in the backup `folder`: `name` in there belongs
/// at `original` (written as seen from `out_dir`).
fn note_original(folder: &Path, name: &Path, original: &Path, out_dir: &Path) -> Result<()> {
    let original = original.strip_prefix(out_dir).unwrap_or(original);
    let mut list = std::fs::File::options()
        .create(true)
        .append(true)
        .open(folder.join(LIST))?;
    list.write_all(format!("{} = {original:?}\n", name.display()).as_bytes())?;
    list.sync_data()
}

/// What tells whether an entry is still the one that was extracted.
#[derive(Debug, PartialEq, Eq)]
enum Mark {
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
struct Inode {
    number: u64,
    changed: (i64, i64),
}

/// The marks of a tree, by path below its top (the top itself is "").
type Marks = HashMap<PathBuf, Mark>;

fn mark(path: &Path) -> Result<Marks> {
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
fn note_move(marks: &mut Marks, to: &Path) {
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
fn on_local_disk(path: &Path) -> bool {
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
fn on_local_disk(_: &Path) -> bool {
    false
}

/// True if everything at `path` is still as in `marks`, where it is at
/// `rel`. `moved`: the top was just moved, so its change time says nothing.
fn ours(path: &Path, rel: &Path, marks: &Marks, moved: bool) -> Result<bool> {
    let mut now = mark(path)?;
    if moved
        && let Some(Mark::File { inode: Some(i), .. }) = now.get_mut(Path::new(""))
        && let Some(Mark::File {
            inode: Some(was), ..
        }) = marks.get(rel)
    {
        i.changed = was.changed;
    }
    Ok(now
        .iter()
        .all(|(below, m)| marks.get(&join(rel, below)) == Some(m)))
}

/// An undo under way.
struct Undo {
    /// Things in a work folder that may not be ours, and where they belong.
    stranded: Vec<(PathBuf, PathBuf)>,
    #[cfg(test)]
    in_between: Option<InBetween>,
}

impl Undo {
    /// Moves `to` back to `from` (a work folder, deleted next), but only
    /// what is still as it was extracted. Anything someone added or changed
    /// since stays where it is, and makes this an error. `rel` is where in
    /// `marks` these two are.
    fn take_back(&mut self, from: &Path, to: &Path, rel: &Path, marks: &Marks) -> Result<()> {
        match ours(to, rel, marks, false) {
            Ok(true) => {
                rename_new(to, from)?;
                // Again, now that its place in the output folder is out of
                // reach: it can have changed just before the move.
                let still_ours = self
                    .in_between(from, to)
                    .and_then(|()| ours(from, rel, marks, true));
                if matches!(still_ours, Ok(true)) {
                    return Ok(());
                }
                if let Err(e) = rename_new(from, to) {
                    self.stranded.push((from.to_path_buf(), to.to_path_buf()));
                    return Err(e);
                }
                still_ours?;
            }
            Ok(false) => {}
            // Someone already removed it.
            Err(e) if e.kind() == ErrorKind::NotFound && !exists(to)? => return Ok(()),
            Err(e) => return Err(e),
        }
        let changed =
            || Error::other("it was changed by something else in the meantime, so it stays");
        let is_dir = std::fs::symlink_metadata(to)?.is_dir();
        if !is_dir || marks.get(rel) != Some(&Mark::Folder) {
            return Err(changed());
        }
        // Something in this folder isn't ours. The rest still goes back.
        std::fs::create_dir(from)?;
        let mut result = Err(changed());
        for entry in std::fs::read_dir(to)?.collect::<Result<Vec<_>>>()? {
            let name = entry.file_name();
            let rel = join(rel, Path::new(&name));
            if marks.contains_key(&rel)
                && let Err(e) = self.take_back(&from.join(&name), &entry.path(), &rel, marks)
            {
                result = Err(e);
            }
        }
        result
    }

    #[cfg(test)]
    fn in_between(&self, from: &Path, to: &Path) -> Result<()> {
        self.in_between.as_ref().map_or(Ok(()), |f| f(from, to))
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
    fn in_between(&self, _: &Path, _: &Path) -> Result<()> {
        Ok(())
    }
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
    static WARN: std::sync::Once = std::sync::Once::new();
    WARN.call_once(|| {
        tracing::warn!(
            path = %to.display(),
            "this disk can't move files in a way that never replaces one appearing at the same \
             moment; don't write to the extract folder while extracting"
        );
    });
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

    /// Taking a file back, then either finding it changed or not being able
    /// to check it, and then not being able to put it back either: it is
    /// kept, listed, and safe from the clean-up.
    #[test]
    fn a_failed_check_and_a_failed_restore_lose_nothing() {
        for check_fails in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path();
            let staged = staging::make_staging(out).unwrap();
            std::fs::create_dir(staged.join("Show")).unwrap();
            for f in ["file", "Show/x", "ours"] {
                std::fs::write(staged.join(f), b"new").unwrap();
            }
            let mut moves = Moves::default();
            for f in ["file", "Show", "ours"] {
                moves.place(&staged.join(f), &out.join(f)).unwrap();
            }
            moves.in_between = Some(Box::new(move |from, to| {
                if from.ends_with("ours") {
                    return Ok(());
                }
                // Theirs, written just before it was taken back, and
                // another one in its place since.
                let (theirs, place) = if from.ends_with("Show") {
                    (from.join("x"), to.join("other"))
                } else {
                    (from.to_path_buf(), to.to_path_buf())
                };
                std::fs::write(theirs, b"changed by someone")?;
                std::fs::create_dir_all(place.parent().unwrap())?;
                std::fs::write(place, b"a second one")?;
                if check_fails {
                    return Err(Error::other("can't read it"));
                }
                Ok(())
            }));
            assert!(!moves.undo(std::slice::from_ref(&staged)));
            assert!(!staged.exists() && !out.join("ours").exists());

            staging::remove_abandoned(out);
            let kept: Vec<_> = std::fs::read_dir(out)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.to_string_lossy().contains(".seedsync-extract-backup-"))
                .collect();
            assert_eq!(kept.len(), 1, "{kept:?}");
            let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
            for f in ["file", "Show/x"] {
                assert_eq!(read(kept[0].join(f)), "changed by someone", "{f}");
            }
            assert_eq!(read(out.join("file")), "a second one");
            assert_eq!(read(out.join("Show/other")), "a second one");
            let list = read(kept[0].join(LIST));
            assert_eq!(list, "Show = \"Show\"\nfile = \"file\"\n");
        }
    }

    /// Same size, and the modification time set back: on a local disk the
    /// change time still tells.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_edit_that_hides_its_time_is_noticed_on_a_local_disk() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        if !on_local_disk(out) {
            eprintln!("skipping: the temp folder isn't on a known local disk");
            return;
        }
        let staged = staging::make_staging(out).unwrap();
        std::fs::write(staged.join("x"), b"new").unwrap();
        let time = std::fs::metadata(staged.join("x"))
            .unwrap()
            .modified()
            .unwrap();
        let mut moves = Moves::default();
        moves.place(&staged.join("x"), &out.join("x")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(out.join("x"), b"me!").unwrap();
        let f = std::fs::File::options()
            .write(true)
            .open(out.join("x"))
            .unwrap();
        f.set_modified(time).unwrap();
        assert!(!moves.undo(&[staged]));
        assert_eq!(std::fs::read(out.join("x")).unwrap(), b"me!");
    }

    /// Someone edits, replaces, adds to or removes published files before
    /// the undo: their versions stay, ours go.
    #[test]
    fn an_undo_leaves_what_others_changed() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let staged = staging::make_staging(out).unwrap();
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

        assert!(!moves.undo(std::slice::from_ref(&staged)));
        assert!(!staged.exists());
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
        let staged = staging::make_staging(out).unwrap();
        std::fs::write(staged.join("x"), b"new").unwrap();
        std::fs::write(out.join("x"), b"old").unwrap();
        let mut moves = Moves::default();
        moves
            .replace(&staged.join("x"), &out.join("x"), out)
            .unwrap();
        assert_eq!(std::fs::read(out.join("x")).unwrap(), b"new");
        let backup = moves.backups[0].1.clone();
        // The staging folder is gone, so the new file can't go back.
        std::fs::remove_dir(&staged).unwrap();
        assert!(!moves.undo(&[staged]));
        assert_eq!(std::fs::read(backup.join("0")).unwrap(), b"old");
    }
}

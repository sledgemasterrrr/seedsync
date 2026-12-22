//! Moving files into place so that it can be undone.
//!
//! The rules, for whoever changes this:
//!
//! 1. Before the first move, every output folder gets a protected folder
//!    (`.seedsync-extract-backup-*`) with room for everything that may have to
//!    be set aside, and a list of what belongs where, written to disk. If that
//!    can't be made, nothing moves.
//! 2. Nothing is ever renamed over something else, and nothing that was in the
//!    output folder goes anywhere but the protected folder.
//! 3. A protected folder with something in it is only removed once what
//!    replaced it is on disk: the new files are synced before the first move,
//!    the folders they went to after the last. If that fails, it stays.
//! 4. If a move fails, the ones before it are taken back in reverse order. If
//!    anything goes wrong during that, it stops there: nothing more is
//!    touched, and the error says where the files are.
//!
//! In a protected folder, `old/3` is what was replaced by move 3 and `new/3`
//! what move 3 put there and was taken back. The list is beside those folders,
//! so no name in an archive can get in its way.

use crate::marks::{Marks, mark, note_move, ours};
use crate::staging::{self, kept_files_in, remove_tree};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{Error, ErrorKind, Result, Write};
use std::path::{Path, PathBuf};

/// The list in a protected folder.
const LIST: &str = "original-names.txt";

/// One move into the output folder.
#[derive(Debug, Clone)]
pub(crate) struct Move {
    pub from: PathBuf,
    pub to: PathBuf,
    /// Something different is at `to` and is to be replaced.
    pub replace: bool,
    /// The output folder `to` is in.
    pub out_dir: PathBuf,
}

/// Why not everything was moved.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The output folder is as it was. The number is of the move that failed.
    Undone(usize, Error),
    /// The undo stopped halfway, for the second reason. Things set aside are
    /// in these protected folders (none if everything is in the output
    /// folder).
    Halfway(usize, Error, Error, Vec<PathBuf>),
    /// Everything was moved, but it isn't sure to survive a power cut. What
    /// was replaced is still in these protected folders.
    Unsaved(Error, Vec<PathBuf>),
}

/// A step about to be taken, for tests to make it fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Point {
    /// Writing a new file to disk, before anything moves.
    SyncNew,
    /// Making the protected folders.
    Prepare,
    /// Setting aside what is replaced.
    Save,
    /// Moving into place.
    Place,
    /// Writing the folders things were moved to to disk, before what was
    /// replaced is removed. After an undo too.
    SyncFolders,
    /// Undo: taking back what was placed.
    TakeBack,
    /// Undo: checking what was taken back.
    Check,
    /// Undo: it isn't ours, so it goes back to its place.
    PutBack,
    /// Undo: putting back what was replaced.
    Restore,
}

type Fault<'a> = &'a dyn Fn(Point, &Path) -> Result<()>;

/// Makes all the moves, or none.
pub(crate) fn run(moves: &[Move], stopped: &dyn Fn() -> bool) -> std::result::Result<(), Failure> {
    run_with(moves, stopped, &|_, _| Ok(()))
}

fn run_with(
    moves: &[Move],
    stopped: &dyn Fn() -> bool,
    fault: Fault<'_>,
) -> std::result::Result<(), Failure> {
    if moves.is_empty() {
        return Ok(());
    }
    let replaces = moves.iter().any(|m| m.replace);
    if replaces {
        for (i, m) in moves.iter().enumerate() {
            (fault)(Point::SyncNew, &m.from)
                .and_then(|()| sync_tree(&m.from, stopped))
                .map_err(|e| Failure::Undone(i, e))?;
        }
    }
    let folders = protected_folders(moves, fault).map_err(|e| Failure::Undone(0, e))?;
    let mut run = Run {
        moves,
        folders,
        fault,
        done: Vec::new(),
    };
    for i in 0..moves.len() {
        let result = if stopped() {
            Err(Error::other("stopped"))
        } else {
            run.make(i)
        };
        if let Err(e) = result {
            return Err(match run.undo().and_then(|()| run.sync_folders()) {
                Ok(()) => {
                    run.remove_folders();
                    Failure::Undone(i, e)
                }
                Err(second) => Failure::Halfway(i, e, second, run.folders_in_use()),
            });
        }
    }
    match run.sync_folders() {
        Ok(()) => {
            run.remove_folders();
            Ok(())
        }
        Err(e) => Err(Failure::Unsaved(e, run.folders_in_use())),
    }
}

/// Something that was done and may have to be undone.
enum Done {
    /// What was at the destination of this move is in `old`.
    Saved(usize),
    /// This move was made, with things that looked like this.
    Placed(usize, Marks),
}

struct Run<'a> {
    moves: &'a [Move],
    /// Output folder and its protected folder.
    folders: Vec<(PathBuf, PathBuf)>,
    fault: Fault<'a>,
    done: Vec<Done>,
}

impl Run<'_> {
    /// Where something of move `i` is set aside.
    fn aside(&self, kind: &str, i: usize) -> Result<PathBuf> {
        self.folders
            .iter()
            .find(|(out_dir, _)| *out_dir == self.moves[i].out_dir)
            .map(|(_, folder)| folder.join(kind).join(i.to_string()))
            .ok_or_else(|| Error::other("no protected folder"))
    }

    fn make(&mut self, i: usize) -> Result<()> {
        let Move {
            from, to, replace, ..
        } = &self.moves[i];
        let mut marks = mark(from)?;
        if *replace {
            (self.fault)(Point::Save, to)?;
            rename_new(to, &self.aside("old", i)?)?;
            self.done.push(Done::Saved(i));
        }
        (self.fault)(Point::Place, to)?;
        rename_new(from, to)?;
        note_move(&mut marks, to);
        self.done.push(Done::Placed(i, marks));
        Ok(())
    }

    /// Takes everything back, up to the first thing that goes wrong.
    fn undo(&mut self) -> Result<()> {
        while let Some(done) = self.done.pop() {
            match done {
                Done::Saved(i) => {
                    let to = &self.moves[i].to;
                    (self.fault)(Point::Restore, to)?;
                    rename_new(&self.aside("old", i)?, to)?;
                }
                Done::Placed(i, marks) => self.take_back(i, &marks)?,
            }
        }
        Ok(())
    }

    fn take_back(&self, i: usize, marks: &Marks) -> Result<()> {
        let to = &self.moves[i].to;
        let changed = || {
            Error::other(format!(
                "{} was changed by something else in the meantime",
                to.display()
            ))
        };
        if !exists(to)? {
            // Someone already removed it.
            return Ok(());
        }
        if !ours(to, marks, false)? {
            return Err(changed());
        }
        let aside = self.aside("new", i)?;
        (self.fault)(Point::TakeBack, to)?;
        rename_new(to, &aside)?;
        // Again, now that nobody finds it at its place: it can have changed
        // just before the move.
        let still_ours =
            (self.fault)(Point::Check, &aside).and_then(|()| ours(&aside, marks, true));
        if matches!(still_ours, Ok(true)) {
            return Ok(());
        }
        (self.fault)(Point::PutBack, to)?;
        rename_new(&aside, to)?;
        Err(still_ours.err().unwrap_or_else(changed))
    }

    /// Makes sure the moves survive a power cut. Nothing to do if nothing was
    /// to be replaced: the archive still has the rest.
    fn sync_folders(&self) -> Result<()> {
        if !self.moves.iter().any(|m| m.replace) {
            return Ok(());
        }
        let folders: BTreeSet<_> = self.moves.iter().filter_map(|m| m.to.parent()).collect();
        for folder in folders {
            (self.fault)(Point::SyncFolders, folder)?;
            sync_folder(folder)?;
        }
        // Someone else's interrupted extraction, set aside with its folder.
        for (_, folder) in &self.folders {
            if let Some(kept) = kept_files_in(&folder.join("old"))? {
                return Err(kept_error(&kept));
            }
        }
        Ok(())
    }

    /// When all is done or undone: what is in the protected folders was
    /// replaced as asked, or is surely ours.
    fn remove_folders(&self) {
        for (_, folder) in &self.folders {
            remove_tree(folder);
        }
    }

    /// Removes the protected folders with nothing in them, and returns the
    /// others.
    fn folders_in_use(&self) -> Vec<PathBuf> {
        let mut folders: Vec<_> = self.folders.iter().map(|(_, f)| f.clone()).collect();
        folders.retain(|f| !remove_unused(f));
        folders
    }
}

/// Makes a protected folder in every output folder, and checks that it works.
fn protected_folders(moves: &[Move], fault: Fault<'_>) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut folders: Vec<(PathBuf, PathBuf)> = Vec::new();
    let made = (|| {
        for m in moves {
            if folders.iter().any(|(out_dir, _)| *out_dir == m.out_dir) {
                continue;
            }
            let folder = staging::make_backup(&m.out_dir)?;
            folders.push((m.out_dir.clone(), folder.clone()));
            prepare(&folder, &m.out_dir, moves, fault)?;
        }
        Ok(())
    })();
    match made {
        Ok(()) => Ok(folders),
        Err(e) => {
            for (_, folder) in folders {
                remove_tree(&folder);
            }
            Err(e)
        }
    }
}

fn prepare(folder: &Path, out_dir: &Path, moves: &[Move], fault: Fault<'_>) -> Result<()> {
    let (old, new) = (folder.join("old"), folder.join("new"));
    std::fs::create_dir(&old)?;
    std::fs::create_dir(&new)?;
    let mut list = String::from(
        "SeedSync was moving extracted files into the folder this one is in when something\n\
         went wrong. old/ has files that were being replaced, new/ has extracted files that\n\
         were taken out again. To put one back, move it to the place given here. Numbers\n\
         that aren't in old/ or new/ need nothing.\n\n",
    );
    for (i, m) in moves.iter().enumerate() {
        if m.out_dir == out_dir {
            let to = m.to.strip_prefix(out_dir).unwrap_or(&m.to);
            if m.replace {
                let _ = writeln!(list, "old/{i} = {to:?}");
            }
            let _ = writeln!(list, "new/{i} = {to:?}");
        }
    }
    (fault)(Point::Prepare, folder)?;
    let path = folder.join(LIST);
    let mut file = std::fs::File::create_new(&path)?;
    file.write_all(list.as_bytes())?;
    file.sync_all()?;
    if std::fs::read(&path)? != list.as_bytes() {
        return Err(Error::other("the list of files could not be written"));
    }
    // Moving in and out must work.
    let probe = new.join("probe");
    std::fs::File::create_new(&probe)?;
    rename_new(&probe, &old.join("probe"))?;
    std::fs::remove_file(old.join("probe"))?;
    // So the folder itself survives a power cut.
    for dir in [&old, &new, folder, out_dir] {
        sync_folder(dir)?;
    }
    Ok(())
}

/// Writes a new file, or a folder with everything in it, to disk.
fn sync_tree(path: &Path, stopped: &dyn Fn() -> bool) -> Result<()> {
    if stopped() {
        return Err(Error::other("stopped"));
    }
    let kind = std::fs::symlink_metadata(path)?.file_type();
    if kind.is_dir() {
        for entry in std::fs::read_dir(path)? {
            sync_tree(&entry?.path(), stopped)?;
        }
        sync_folder(path)
    } else if kind.is_file() {
        // The SMB client only passes a sync on for files open for writing.
        // A read-only file can't be opened that way.
        std::fs::File::options()
            .write(true)
            .open(path)
            .or_else(|_| std::fs::File::open(path))?
            .sync_all()
    } else {
        // A link is part of its folder.
        Ok(())
    }
}

/// Writes a folder's list of names to disk. Some network shares can't do
/// that for a folder at all; there it is up to the server.
fn sync_folder(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use rustix::io::Errno;
        let result = std::fs::File::open(dir)?.sync_all();
        let unknown = |e: &Error| {
            matches!(
                Errno::from_io_error(e),
                Some(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP)
            )
        };
        match result {
            Err(e) if unknown(&e) => {
                tracing::debug!(path = %dir.display(), error = %e, "this disk can't sync folders");
            }
            other => return other,
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Why a folder with `kept` in it is not removed.
pub(crate) fn kept_error(kept: &Path) -> Error {
    Error::other(format!(
        "{} still has files kept from an interrupted extraction. Move them out or delete that \
         folder first; original-names.txt in it says where they belong",
        kept.display()
    ))
}

/// True if a protected folder has anything in it but its list.
pub(crate) fn in_use(folder: &Path) -> Result<bool> {
    let entries = match std::fs::read_dir(folder) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let is_dir = entry.file_type()?.is_dir();
        let unused = if is_dir && (name == "old" || name == "new") {
            std::fs::read_dir(entry.path())?.next().is_none()
        } else {
            !is_dir && name == LIST
        };
        if !unused {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Removes a protected folder if nothing is set aside in it. False if it is
/// still there. Only ever removes empty folders and the list.
pub(crate) fn remove_unused(folder: &Path) -> bool {
    let (old, new) = (folder.join("old"), folder.join("new"));
    let empty = |dir: &Path| std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
    empty(&old)
        && empty(&new)
        && std::fs::remove_dir(old).is_ok()
        && std::fs::remove_dir(new).is_ok()
        && std::fs::remove_file(folder.join(LIST)).is_ok()
        && std::fs::remove_dir(folder).is_ok()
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
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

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

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// Every file under `dir` with its contents.
    fn files(dir: &Path) -> BTreeMap<PathBuf, String> {
        let mut all = BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    let rel = e.path().strip_prefix(dir).unwrap().to_path_buf();
                    all.insert(rel, std::fs::read_to_string(e.path()).unwrap());
                }
            }
        }
        all
    }

    /// Two output folders, one in the other, with files and folders being
    /// replaced, and archives holding things called like the list.
    fn setup(root: &Path) -> (PathBuf, Vec<Move>) {
        let out = root.join("out");
        let inner = out.join("Sub");
        for f in ["file", LIST, "folder/a", "folder/b", "Sub/inner"] {
            write(&out.join(f), &format!("mine {f}"));
        }
        let work = root.join("work");
        let mut moves = Vec::new();
        for (to, below, replace, out_dir) in [
            ("first", "", false, &out),
            ("file", "", true, &out),
            // A file and, in the other folder, a folder with that name.
            (LIST, "", true, &out),
            ("folder", "", true, &out),
            ("Show", "/x", false, &out),
            ("inner", "", true, &inner),
            (LIST, "/old", false, &inner),
        ] {
            let from = work.join(moves.len().to_string());
            write(&work.join(format!("{}{below}", moves.len())), "new");
            moves.push(Move {
                from,
                to: out_dir.join(to),
                replace,
                out_dir: out_dir.clone(),
            });
        }
        (out, moves)
    }

    /// Where the lists say files that were set aside belong, read as a
    /// person would: place -> contents.
    fn set_aside(out: &Path) -> Vec<(PathBuf, String)> {
        let mut found = Vec::new();
        for (rel, text) in files(out) {
            let parts: Vec<_> = rel.iter().map(|p| p.to_str().unwrap()).collect();
            let Some(at) = parts.iter().position(|p| p.contains("-backup-")) else {
                continue;
            };
            if parts.len() == at + 2 {
                continue; // The list.
            }
            let base: PathBuf = parts[..at].iter().collect();
            let list = out.join(&base).join(parts[at]).join(LIST);
            let list = std::fs::read_to_string(list).unwrap();
            let start = format!("{}/{} = ", parts[at + 1], parts[at + 2]);
            let line = list.lines().find_map(|l| l.strip_prefix(&start)).unwrap();
            let below: PathBuf = parts[at + 3..].iter().collect();
            let place = base.join(line.trim_matches('"')).join(below);
            // join("") adds a slash; components drop it.
            found.push((place.components().collect(), text));
        }
        found
    }

    /// Fails at step `first` and then again at every later step in turn,
    /// with someone changing files at the worst moment or not. Whatever
    /// happens, every file that was there and every change made since is in
    /// its place or listed in a protected folder, also after a clean-up.
    #[test]
    fn any_two_failures_together_lose_nothing() {
        let (mut undone, mut halfway, mut unsaved) = (0, 0, 0);
        let mut points = std::collections::HashSet::new();
        for edit in [false, true] {
            for first in 0.. {
                let mut reached_first = false;
                for second in first + 1.. {
                    let dir = tempfile::tempdir().unwrap();
                    let (out, moves) = setup(dir.path());
                    let before = files(&out);
                    let step = Cell::new(0);
                    let edits = RefCell::new(BTreeMap::new());
                    let failed = RefCell::new(Vec::new());
                    let fault = |point: Point, path: &Path| {
                        let now = step.get();
                        step.set(now + 1);
                        if edit && point == Point::Check && edits.borrow().is_empty() {
                            // Changed just before it was taken back.
                            let i: usize =
                                path.file_name().unwrap().to_str().unwrap().parse().unwrap();
                            let file = if path.is_dir() {
                                path.join("added")
                            } else {
                                path.into()
                            };
                            write(&file, "changed by someone");
                            let place = moves[i].to.join(file.strip_prefix(path).unwrap());
                            let place = place
                                .strip_prefix(&out)
                                .unwrap()
                                .components()
                                .collect::<PathBuf>();
                            edits
                                .borrow_mut()
                                .insert(place, "changed by someone".to_owned());
                        }
                        if now == first || now == second {
                            failed.borrow_mut().push(point);
                            return Err(Error::other(format!("no {point:?}")));
                        }
                        Ok(())
                    };
                    let result = run_with(&moves, &|| false, &fault);
                    staging::remove_abandoned(&out);
                    staging::remove_abandoned(&out.join("Sub"));
                    let failed = failed.into_inner();
                    points.extend(failed.iter().map(|p| format!("{p:?}")));
                    reached_first |= !failed.is_empty();

                    let after = files(&out);
                    let aside = set_aside(&out);
                    let kept = |place: &PathBuf, text: &String| {
                        after.get(place) == Some(text)
                            || aside.iter().any(|(p, t)| p == place && t == text)
                    };
                    let what = format!("edit {edit}, failed {failed:?}, {result:?}");
                    if !failed.is_empty() {
                        for (place, text) in before.iter().chain(edits.borrow().iter()) {
                            assert!(kept(place, text), "{} is lost: {what}", place.display());
                        }
                    }
                    match &result {
                        Ok(()) => assert!(failed.is_empty(), "{what}"),
                        Err(Failure::Undone(..)) => {
                            undone += 1;
                            assert_eq!(after, before, "{what}");
                        }
                        Err(Failure::Halfway(_, _, _, folders)) => {
                            halfway += 1;
                            assert_eq!(folders.is_empty(), aside.is_empty(), "{what}");
                        }
                        Err(Failure::Unsaved(_, folders)) => {
                            unsaved += 1;
                            assert_eq!(folders.len(), 2, "{what}");
                            assert_eq!(after[Path::new("file")], "new", "{what}");
                        }
                    }
                    if failed.len() < 2 {
                        break; // No later step to fail at.
                    }
                }
                if !reached_first {
                    break; // Everything was moved.
                }
            }
        }
        eprintln!(
            "{undone} undone, {halfway} stopped halfway, {unsaved} unsaved, failed at {points:?}"
        );
        assert_eq!(points.len(), 9, "every kind of step must have failed");
        assert!(undone > 10 && halfway > 50 && unsaved > 0);
    }

    /// Someone puts another file in the place of one being taken back that
    /// they had also changed: both are kept.
    #[test]
    fn a_changed_file_whose_place_is_taken_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (out, moves) = setup(dir.path());
        let fault = |point: Point, path: &Path| {
            if point == Point::Check && path.ends_with("0") {
                write(path, "theirs");
                write(&out.join("first"), "theirs too");
            }
            match point {
                Point::Save if path.ends_with("file") => Err(Error::other("no")),
                _ => Ok(()),
            }
        };
        let result = run_with(&moves, &|| false, &fault);
        let Err(Failure::Halfway(1, _, _, folders)) = result else {
            panic!("{result:?}");
        };
        assert_eq!(folders.len(), 1);
        assert_eq!(files(&out)[Path::new("first")], "theirs too");
        assert_eq!(set_aside(&out), [("first".into(), "theirs".into())]);
    }

    /// Changed, or added to, before the undo even starts.
    #[test]
    fn an_undo_stops_at_what_others_changed() {
        let dir = tempfile::tempdir().unwrap();
        let (out, moves) = setup(dir.path());
        let fault = |point: Point, path: &Path| {
            if point == Point::Save && path.ends_with("inner") {
                write(&out.join("Show/added"), "theirs");
                return Err(Error::other("no"));
            }
            Ok(())
        };
        let before = files(&out);
        let result = run_with(&moves, &|| false, &fault);
        assert!(matches!(result, Err(Failure::Halfway(5, ..))), "{result:?}");
        assert_eq!(files(&out)[Path::new("Show/added")], "theirs");
        let aside: BTreeMap<_, _> = set_aside(&out).into_iter().collect();
        for f in ["file", LIST, "folder/a", "folder/b"] {
            assert_eq!(aside[Path::new(f)], before[Path::new(f)], "{f}");
        }
    }
}

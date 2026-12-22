//! Moving files into place so that it can be undone.
//!
//! Every move is written down. If one fails, or SeedSync is told to stop
//! halfway, they are taken back in reverse order and the output folder is as
//! it was. Files that get replaced are kept in a backup folder until
//! everything has landed.

use crate::staging::{self, remove_tree};
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};

enum Step {
    /// `from` in the staging folder went to `to`.
    Placed { from: PathBuf, to: PathBuf },
    /// `original` is kept as `backup`. Until `gone`, it is also still in
    /// its own place.
    Saved {
        backup: PathBuf,
        original: PathBuf,
        gone: bool,
    },
}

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
        rename_new(from, to)?;
        self.placed(from, to);
        Ok(())
    }

    /// Moves `from` over the different entry at `to`, which is kept in a
    /// backup folder in `out_dir`.
    pub fn replace(&mut self, from: &Path, to: &Path, out_dir: &Path) -> Result<()> {
        let backup = self.backup_folder(out_dir)?.join(self.saved.to_string());
        self.saved += 1;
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
        self.placed(from, to);
        Ok(())
    }

    /// Everything landed: the replaced files can go.
    pub fn finish(self) {
        for (_, dir) in self.backups {
            remove_tree(&dir);
        }
    }

    /// Takes every move back. False if something couldn't be; the backup
    /// folders are then kept, so nothing is lost.
    pub fn undo(self) -> bool {
        let mut complete = true;
        for step in self.done.into_iter().rev() {
            let (what, result) = match step {
                Step::Placed { from, to } => {
                    let r = std::fs::rename(&to, from);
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

    fn placed(&mut self, from: &Path, to: &Path) {
        self.done.push(Step::Placed {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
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
    // Two steps, the best such a disk allows. (A folder can only ever
    // replace an empty folder.)
    match std::fs::symlink_metadata(to) {
        Ok(_) => Err(Error::new(
            ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => std::fs::rename(from, to),
        Err(e) => Err(e),
    }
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

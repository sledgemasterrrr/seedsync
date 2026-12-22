//! A folder this program made and may delete again, but never one that
//! somebody else put in its place.

use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, openat, statat, unlinkat};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A folder with a randomly named marker file in it. The folder found at a
/// path is ours only if the marker is in it. Inode numbers would not do:
/// some network and FUSE file systems change them.
#[derive(Debug)]
pub struct OwnFolder {
    parent: File,
    name: OsString,
    open: File,
    marker: OsString,
    path: PathBuf,
}

impl OwnFolder {
    /// Makes the folder `name` in `parent`. Fails with `AlreadyExists` if
    /// there is anything at that name.
    pub fn create(parent: &Path, name: &OsStr, mode: Mode) -> Result<Self> {
        let parent = parent.canonicalize()?;
        let path = parent.join(name);
        let parent = File::open(parent)?;
        mkdirat(&parent, name, mode)?;
        let open = File::from(openat(
            &parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let marker = random_name()?;
        let folder = Self {
            parent,
            name: name.to_owned(),
            open,
            marker,
            path,
        };
        folder.mark()?;
        Ok(folder)
    }

    /// Makes a folder with a random name that starts with `prefix`.
    pub fn create_random(parent: &Path, prefix: &str) -> Result<Self> {
        let made = tempfile::Builder::new()
            .prefix(prefix)
            .make_in(parent, |p| {
                Self::create(parent, p.file_name().unwrap_or_default(), Mode::RWXU)
            })?;
        let (folder, path) = made.into_parts();
        // It is deleted by `delete`, not when this goes out of scope.
        let _ = path.keep();
        Ok(folder)
    }

    /// Where it was made.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The folder itself, wherever it is now. Only works in this process.
    /// Ends in `/.` because `/proc/self/fd/N` alone is a link, which code
    /// that doesn't follow links would skip.
    pub fn inside(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}/.", self.open.as_raw_fd()))
    }

    /// Fails unless [`OwnFolder::path`] still leads to this folder.
    pub fn check(&self) -> Result<()> {
        self.checker()()
    }

    /// The same check as [`OwnFolder::check`], for another task.
    pub fn checker(&self) -> impl Fn() -> Result<()> + Clone + Send + Sync + 'static {
        let marker = self.path.join(&self.marker);
        move || match std::fs::symlink_metadata(&marker) {
            Ok(_) => Ok(()),
            Err(_) => Err(replaced()),
        }
    }

    /// Deletes the folder with the `known` files and folders in it. Fails
    /// if there is anything else, which stays. If another folder is in its
    /// place now, that one is left alone, and so is this one.
    ///
    /// A write that was under way when a download was cut off can still
    /// land, so it is tried again for a moment.
    pub async fn delete(&self, known: &Known) -> Result<()> {
        let mut tries = 0;
        loop {
            let result = self.in_place().and_then(|()| {
                self.empty(known)?;
                self.remove()
            });
            tries += 1;
            match result {
                Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty && tries < 20 => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                other => return other,
            }
        }
    }

    /// Deletes the folder only if there is nothing in it.
    pub fn delete_if_empty(&self) -> Result<()> {
        self.in_place()?;
        for entry in std::fs::read_dir(self.inside())? {
            if entry?.file_name() != self.marker {
                return Err(ErrorKind::DirectoryNotEmpty.into());
            }
        }
        self.remove()
    }

    fn mark(&self) -> Result<()> {
        openat(
            &self.open,
            &self.marker,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        Ok(())
    }

    fn marker_by_name(&self) -> PathBuf {
        Path::new(&self.name).join(&self.marker)
    }

    /// Fails unless the folder is still at its name in its parent folder,
    /// wherever that is now.
    fn in_place(&self) -> Result<()> {
        statat(
            &self.parent,
            self.marker_by_name(),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map(drop)
        .map_err(|_| replaced())
    }

    /// Deletes what is `known`, through the open folder. Fails if there is
    /// anything else but the marker.
    fn empty(&self, known: &Known) -> Result<()> {
        let mut others = Vec::new();
        self.empty_sub(Path::new(""), known, &mut others)?;
        let Some(first) = others.first() else {
            return Ok(());
        };
        let more = match others.len() {
            1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        Err(Error::other(format!(
            "'{}'{more} in it isn't from this test, so it is left alone",
            first.display()
        )))
    }

    fn empty_sub(&self, sub: &Path, known: &Known, others: &mut Vec<PathBuf>) -> Result<()> {
        for entry in std::fs::read_dir(self.inside().join(sub))? {
            let entry = entry?;
            let rel = sub.join(entry.file_name());
            // A download that was just stopped can still rename a file of
            // its own while this runs.
            let kind = match entry.file_type() {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                kind => kind?,
            };
            if kind.is_dir() && known.folders.contains(&rel) {
                let before = others.len();
                self.empty_sub(&rel, known, others)?;
                if others.len() == before {
                    gone(std::fs::remove_dir(entry.path()))?;
                }
            } else if kind.is_file() && known.files.contains(&rel) {
                gone(std::fs::remove_file(entry.path()))?;
            } else if rel.as_os_str() != self.marker {
                others.push(rel);
            }
        }
        Ok(())
    }

    /// Deletes the marker and then the empty folder. The marker is deleted
    /// by the folder's name, so this ends here if another folder has that
    /// name.
    fn remove(&self) -> Result<()> {
        unlinkat(&self.parent, self.marker_by_name(), AtFlags::empty()).map_err(|_| replaced())?;
        let removed = unlinkat(&self.parent, &self.name, AtFlags::REMOVEDIR);
        if removed.is_err() {
            // Still there, so it must stay recognisable.
            self.mark()?;
        }
        Ok(removed?)
    }
}

/// Something that is no longer there needs no deleting.
fn gone(removed: Result<()>) -> Result<()> {
    match removed {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn replaced() -> Error {
    Error::other("it was moved or replaced during the test, so it is left alone")
}

/// What may be deleted in an [`OwnFolder`], by path relative to it.
#[derive(Debug, Default)]
pub struct Known {
    /// Files, but not links or folders with these names.
    pub files: HashSet<PathBuf>,
    /// Folders. They go only when nothing unknown is in them.
    pub folders: HashSet<PathBuf>,
}

/// A file name nobody else uses. Makes no file.
fn random_name() -> Result<OsString> {
    let made = tempfile::Builder::new()
        .prefix(".seedsync-benchmark-")
        .rand_bytes(16)
        .make_in("/", |p| Ok(p.file_name().unwrap_or_default().to_owned()))?;
    let (name, path) = made.into_parts();
    // There is no file to delete.
    let _ = path.keep();
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn folder(parent: &Path) -> OwnFolder {
        OwnFolder::create_random(parent, "test-").unwrap()
    }

    fn known(files: &[&str], folders: &[&str]) -> Known {
        Known {
            files: files.iter().map(PathBuf::from).collect(),
            folders: folders.iter().map(PathBuf::from).collect(),
        }
    }

    #[tokio::test]
    async fn is_deleted_with_what_the_test_made() {
        let parent = tempfile::tempdir().unwrap();
        fs::write(parent.path().join("theirs"), b"keep").unwrap();
        let f = folder(parent.path());
        fs::create_dir_all(f.path().join("Show/Sub")).unwrap();
        fs::write(f.path().join("Show/Sub/a"), b"x").unwrap();
        assert!(f.path().join(&f.marker).is_file());
        assert!(fs::symlink_metadata(f.inside()).unwrap().is_dir());
        f.check().unwrap();
        f.delete(&known(&["Show/Sub/a", "b"], &["Show", "Show/Sub"]))
            .await
            .unwrap();
        assert!(!f.path().exists());
        assert_eq!(fs::read(parent.path().join("theirs")).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn anything_else_in_it_stays() {
        let parent = tempfile::tempdir().unwrap();
        let f = folder(parent.path());
        let at = |p: &str| f.path().join(p);
        fs::create_dir_all(at("Show/Sub")).unwrap();
        fs::create_dir_all(at("Mine")).unwrap();
        fs::write(at("Show/a"), b"x").unwrap();
        fs::write(at("Show/theirs"), b"keep").unwrap();
        fs::write(at("Mine/a"), b"keep").unwrap();
        // The right name, but not a file the test made.
        std::os::unix::fs::symlink(at("Mine/a"), at("copy")).unwrap();
        fs::create_dir(at("copy2")).unwrap();
        let known = known(&["Show/a", "copy", "copy2"], &["Show", "Show/Sub"]);
        let e = f.delete(&known).await.unwrap_err().to_string();
        assert!(e.contains("and 3 more"), "{e}");
        assert!(!at("Show/a").exists() && !at("Show/Sub").exists());
        assert_eq!(fs::read(at("Show/theirs")).unwrap(), b"keep");
        assert_eq!(fs::read(at("Mine/a")).unwrap(), b"keep");
        assert!(at("copy").is_symlink() && at("copy2").is_dir());
        f.check().unwrap();
    }

    #[tokio::test]
    async fn a_folder_swapped_in_is_not_touched() {
        for theirs in [None, Some("file")] {
            let parent = tempfile::tempdir().unwrap();
            let f = folder(parent.path());
            fs::write(f.path().join("copy"), b"x").unwrap();
            let moved = parent.path().join("moved");
            fs::rename(f.path(), &moved).unwrap();
            assert!(f.check().is_err());
            fs::create_dir(f.path()).unwrap();
            if let Some(name) = theirs {
                fs::write(f.path().join(name), b"keep").unwrap();
            }
            assert!(f.check().is_err());
            assert!(f.delete(&known(&["copy"], &[])).await.is_err());
            assert!(f.delete_if_empty().is_err());
            assert!(f.path().is_dir(), "empty or not, it stays");
            if let Some(name) = theirs {
                assert_eq!(fs::read(f.path().join(name)).unwrap(), b"keep");
            }
            assert_eq!(fs::read(moved.join("copy")).unwrap(), b"x");
        }
    }

    #[tokio::test]
    async fn a_link_swapped_in_is_not_followed() {
        let parent = tempfile::tempdir().unwrap();
        let theirs = tempfile::tempdir().unwrap();
        let f = folder(parent.path());
        fs::rename(f.path(), parent.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(theirs.path(), f.path()).unwrap();
        assert!(f.check().is_err());
        assert!(f.delete(&known(&["copy"], &[])).await.is_err());
        assert!(theirs.path().is_dir());
        assert!(f.path().is_symlink());
    }

    #[tokio::test]
    async fn a_parent_swapped_in_is_not_touched() {
        let top = tempfile::tempdir().unwrap();
        let parent = top.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let f = folder(&parent);
        let moved = top.path().join("moved");
        fs::rename(&parent, &moved).unwrap();
        // The same names again, but not made here.
        fs::create_dir_all(f.path()).unwrap();
        assert!(f.check().is_err());
        // Ours is still in the parent it was made in.
        f.delete(&known(&["copy"], &[])).await.unwrap();
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);
        assert!(f.path().is_dir());
    }

    #[test]
    fn only_an_empty_folder_goes_when_asked() {
        let parent = tempfile::tempdir().unwrap();
        let f = OwnFolder::create(parent.path(), "new".as_ref(), Mode::RWXU).unwrap();
        let again = OwnFolder::create(parent.path(), "new".as_ref(), Mode::RWXU);
        assert_eq!(again.unwrap_err().kind(), ErrorKind::AlreadyExists);
        fs::write(f.path().join("theirs"), b"keep").unwrap();
        assert!(f.delete_if_empty().is_err());
        f.check().unwrap();
        fs::remove_file(f.path().join("theirs")).unwrap();
        f.delete_if_empty().unwrap();
        assert!(!f.path().exists());
    }
}

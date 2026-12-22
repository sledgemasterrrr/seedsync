//! A folder this program made and may delete again, but never one that
//! somebody else put in its place.

use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, openat, statat, unlinkat};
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
        match std::fs::symlink_metadata(self.path.join(&self.marker)) {
            Ok(_) => Ok(()),
            Err(_) => Err(self.replaced()),
        }
    }

    /// Deletes the folder with everything in it. If another folder is in
    /// its place now, that one is left alone, and so is this one.
    ///
    /// A write that was under way when a download was cut off can still
    /// land, so it is tried again for a moment.
    pub async fn delete(&self) -> Result<()> {
        let mut tries = 0;
        loop {
            let result = self.in_place().and_then(|()| {
                self.empty()?;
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

    fn replaced(&self) -> Error {
        Error::other("it was moved or replaced during the test, so it is left alone")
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
        .map_err(|_| self.replaced())
    }

    /// Deletes everything but the marker, through the open folder.
    fn empty(&self) -> Result<()> {
        for entry in std::fs::read_dir(self.inside())? {
            let entry = entry?;
            if entry.file_name() == self.marker {
                continue;
            }
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// Deletes the marker and then the empty folder. The marker is deleted
    /// by the folder's name, so this ends here if another folder has that
    /// name.
    fn remove(&self) -> Result<()> {
        unlinkat(&self.parent, self.marker_by_name(), AtFlags::empty())
            .map_err(|_| self.replaced())?;
        let removed = unlinkat(&self.parent, &self.name, AtFlags::REMOVEDIR);
        if removed.is_err() {
            // Still there, so it must stay recognisable.
            self.mark()?;
        }
        Ok(removed?)
    }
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

    #[tokio::test]
    async fn is_deleted_with_everything_in_it() {
        let parent = tempfile::tempdir().unwrap();
        fs::write(parent.path().join("theirs"), b"keep").unwrap();
        let f = folder(parent.path());
        fs::create_dir_all(f.path().join("Show/Sub")).unwrap();
        fs::write(f.path().join("Show/Sub/a"), b"x").unwrap();
        // A link is deleted, not what it leads to.
        std::os::unix::fs::symlink(parent.path(), f.path().join("link")).unwrap();
        assert!(f.path().join(&f.marker).is_file());
        assert!(fs::symlink_metadata(f.inside()).unwrap().is_dir());
        f.check().unwrap();
        f.delete().await.unwrap();
        assert!(!f.path().exists());
        assert_eq!(fs::read(parent.path().join("theirs")).unwrap(), b"keep");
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
            assert!(f.delete().await.is_err());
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
        assert!(f.delete().await.is_err());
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
        f.delete().await.unwrap();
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

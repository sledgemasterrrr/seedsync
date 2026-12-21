//! Finding what to extract.

use crate::ExtractError;
use std::path::{Path, PathBuf};

/// One archive to unpack, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// The archive (for a split archive, its first part).
    pub archive: PathBuf,
    /// The folder it unpacks into.
    pub out_dir: PathBuf,
    /// Size of the archive in bytes, for overall progress.
    pub size: u64,
}

impl Job {
    /// True for `.tar.gz`, `.tgz` and the like, which `tar` unpacks.
    pub(crate) fn is_compressed_tar(&self) -> bool {
        let name = lower_name(&self.archive);
        [
            ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tbz", ".tar.xz", ".txz", ".tar.lz",
            ".tar.zst",
        ]
        .iter()
        .any(|ext| name.ends_with(ext))
    }
}

fn lower_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// True if the name looks like an archive SeedSync can extract, and is not
/// a later part of a split archive (those are read through the first part).
pub fn is_archive_path(path: &Path) -> bool {
    let name = lower_name(path);
    if !seedsync_core::is_archive_name(&name) && !is_first_numbered_part(&name) {
        return false;
    }
    !is_later_part(&name)
}

/// `x.7z.001`, `x.zip.001`: first part of a numbered split.
fn is_first_numbered_part(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some((stem, num)) if num.len() >= 3 && num.bytes().all(|b| b.is_ascii_digit()) => {
            num.trim_start_matches('0') == "1"
                && (stem.ends_with(".7z") || stem.ends_with(".zip") || stem.ends_with(".rar"))
        }
        _ => false,
    }
}

/// Later parts of split archives: `.part2.rar`, `.r00`, `.7z.002`, `.z01`.
fn is_later_part(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // Old-style rar volumes: x.rar, x.r00, x.r01, ...
    if let Some(n) = ext.strip_prefix('r')
        && n.len() >= 2
        && digits(n)
    {
        return true;
    }
    // Split zip: x.z01, x.z02, ... with x.zip last (the one to open).
    if let Some(n) = ext.strip_prefix('z')
        && n.len() >= 2
        && digits(n)
    {
        return true;
    }
    // New-style rar volumes: x.part1.rar, x.part2.rar (or part01, part001).
    if ext == "rar"
        && let Some((_, part)) = stem.rsplit_once('.')
        && let Some(n) = part.strip_prefix("part")
        && digits(n)
    {
        return n.trim_start_matches('0') != "1";
    }
    // Numbered splits: x.7z.002, x.zip.002, ...
    if ext.len() >= 3 && digits(ext) {
        return ext.trim_start_matches('0') != "1";
    }
    false
}

/// Checks a top-level name from the UI: one path segment, nothing that could
/// point outside the folder.
pub(crate) fn check_name(name: &str) -> Result<(), ExtractError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(ExtractError::BadName(name.to_owned()));
    }
    Ok(())
}

/// Lists the archives to unpack for the top-level `name` in `local_root`,
/// unpacking under `out_base`.
///
/// A file must be an archive. A folder is searched (without following
/// links) and must hold at least one; each unpacks into the matching
/// sub-folder of `out_base`. Empty files are skipped (still downloading or
/// broken), as in v0.8.6.
pub fn plan(local_root: &Path, name: &str, out_base: &Path) -> Result<Vec<Job>, ExtractError> {
    check_name(name)?;
    let root = local_root.join(name);
    let meta = std::fs::symlink_metadata(&root).map_err(|e| ExtractError::io(&root, &e))?;
    if meta.is_file() {
        if !is_archive_path(&root) {
            return Err(ExtractError::NotAnArchive(name.to_owned()));
        }
        if meta.len() == 0 {
            return Err(ExtractError::Empty(name.to_owned()));
        }
        return Ok(vec![Job {
            archive: root,
            out_dir: out_base.to_path_buf(),
            size: meta.len(),
        }]);
    }
    if !meta.is_dir() {
        return Err(ExtractError::NotAnArchive(name.to_owned()));
    }
    let mut jobs = Vec::new();
    let mut stack = vec![PathBuf::from(name)];
    while let Some(rel_dir) = stack.pop() {
        let dir = local_root.join(&rel_dir);
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .map_err(|e| ExtractError::io(&dir, &e))?
            .filter_map(Result::ok)
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(seedsync_core::STAGING_PREFIX)
            {
                // An extraction in progress (or left by a crash).
                continue;
            }
            let rel = rel_dir.join(entry.file_name());
            if kind.is_dir() {
                stack.push(rel);
            } else if kind.is_file() && is_archive_path(&rel) {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if size > 0 {
                    jobs.push(Job {
                        archive: local_root.join(&rel),
                        out_dir: out_base.join(&rel_dir),
                        size,
                    });
                }
            }
        }
    }
    if jobs.is_empty() {
        return Err(ExtractError::NoArchives(name.to_owned()));
    }
    jobs.sort_by(|a, b| a.archive.cmp(&b.archive));
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn split_archives_open_only_the_first_part() {
        let yes = [
            "a.rar",
            "A.RAR",
            "a.part1.rar",
            "a.part01.rar",
            "a.part001.rar",
            "a.zip",
            "a.7z",
            "a.7z.001",
            "a.zip.001",
            "a.tar.gz",
            "a.tgz",
            "a.gz",
            "a.xz",
        ];
        let no = [
            "a.part2.rar",
            "a.part02.rar",
            "a.part10.rar",
            "a.r00",
            "a.r01",
            "a.r123",
            "a.z01",
            "a.7z.002",
            "a.zip.010",
            "a.mkv",
            "a.nfo",
            "rar",
            ".rar",
            "a.001",
            "a.sfv",
        ];
        for n in yes {
            assert!(is_archive_path(Path::new(n)), "{n} should be extracted");
        }
        for n in no {
            assert!(!is_archive_path(Path::new(n)), "{n} should be skipped");
        }
    }

    #[test]
    fn names_that_leave_the_folder_are_refused() {
        for bad in ["", ".", "..", "a/b", "../x", "a\\b", "a\0b"] {
            assert!(
                matches!(check_name(bad), Err(ExtractError::BadName(_))),
                "{bad:?}"
            );
        }
        check_name("Show.S01 [1080p]").unwrap();
    }

    #[test]
    fn folder_archives_unpack_beside_their_folder_path() {
        let local = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let root = local.path().join("Show");
        std::fs::create_dir_all(root.join("CD1")).unwrap();
        std::fs::create_dir_all(root.join("Sample")).unwrap();
        std::fs::write(root.join("show.part1.rar"), b"x").unwrap();
        std::fs::write(root.join("show.part2.rar"), b"x").unwrap();
        std::fs::write(root.join("CD1/cd1.zip"), b"x").unwrap();
        std::fs::write(root.join("CD1/empty.zip"), b"").unwrap();
        std::fs::write(root.join("Sample/sample.mkv"), b"x").unwrap();
        let jobs = plan(local.path(), "Show", out.path()).unwrap();
        let got: Vec<(PathBuf, PathBuf)> = jobs
            .iter()
            .map(|j| {
                (
                    j.archive.strip_prefix(local.path()).unwrap().to_path_buf(),
                    j.out_dir.strip_prefix(out.path()).unwrap().to_path_buf(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("Show/CD1/cd1.zip".into(), "Show/CD1".into()),
                ("Show/show.part1.rar".into(), "Show".into()),
            ]
        );
    }

    #[test]
    fn single_files_must_be_archives() {
        let local = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join("a.zip"), b"x").unwrap();
        std::fs::write(local.path().join("a.mkv"), b"x").unwrap();
        std::fs::write(local.path().join("e.zip"), b"").unwrap();
        std::fs::create_dir(local.path().join("plain")).unwrap();
        let jobs = plan(local.path(), "a.zip", Path::new("/out")).unwrap();
        assert_eq!(jobs[0].out_dir, Path::new("/out"));
        assert!(matches!(
            plan(local.path(), "a.mkv", Path::new("/o")),
            Err(ExtractError::NotAnArchive(_))
        ));
        assert!(matches!(
            plan(local.path(), "e.zip", Path::new("/o")),
            Err(ExtractError::Empty(_))
        ));
        assert!(matches!(
            plan(local.path(), "plain", Path::new("/o")),
            Err(ExtractError::NoArchives(_))
        ));
        assert!(matches!(
            plan(local.path(), "gone", Path::new("/o")),
            Err(ExtractError::Io { .. })
        ));
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// A name accepted for extraction is always one plain path part.
        #[test]
        fn accepted_names_stay_inside(name in "\\PC{0,20}|(\\.\\.|\\.|/|\\\\|[a-z]){0,6}") {
            if check_name(&name).is_ok() {
                let p = Path::new("/downloads").join(&name);
                prop_assert_eq!(p.parent(), Some(Path::new("/downloads")));
            }
        }
    }
}

//! Names on folders that ignore upper and lower case, such as SMB shares.
//!
//! There `README` and `readme` are one file, so an archive (or two archives)
//! holding both would lose one of them without any error. On a normal Linux
//! disk they are two files and must stay so.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// True if the folder holding `probe` ignores case. `probe` must exist and
/// have a name with letters that nothing else there uses in capitals: the
/// staging folder. Asks the file system itself, because the same share can
/// be mounted either way.
pub(crate) fn ignores_case(probe: &Path) -> bool {
    let Some(name) = probe.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    std::fs::symlink_metadata(probe.with_file_name(name.to_uppercase())).is_ok()
}

/// What to compare a path by when case is ignored: equal for paths that
/// differ only by case.
fn folded(path: &Path) -> Vec<u8> {
    // Rebuilt from its parts, so "a//b" and "a/b" are equal.
    let path: PathBuf = path.components().collect();
    fold_name(path.as_os_str())
}

fn fold_name(name: &OsStr) -> Vec<u8> {
    let bytes = name.as_encoded_bytes();
    match std::str::from_utf8(bytes) {
        Ok(s) => s.chars().map(fold).collect::<String>().into_bytes(),
        Err(_) => bytes.to_ascii_lowercase(),
    }
}

/// Which folders ignore case, for the output folders of one batch. They can
/// be on different disks, one inside another.
#[derive(Default)]
pub(crate) struct CaseRules {
    /// By the folder's own key. Folders below follow the nearest one here.
    ignores: HashMap<Vec<u8>, bool>,
}

impl CaseRules {
    /// From the output folders and whether each ignores case. The folders
    /// above one on the same disk are taken to be like it.
    pub fn new<'a>(out_dirs: impl Iterator<Item = (&'a Path, bool)>) -> Self {
        let mut by_path: HashMap<PathBuf, (bool, bool)> = HashMap::new();
        for (out_dir, ignores) in out_dirs {
            for dir in out_dir.ancestors() {
                let own = dir == out_dir;
                let ignores = ignores && (own || same_disk(dir, out_dir));
                let known = by_path.entry(dir.to_path_buf()).or_insert((own, ignores));
                if own {
                    *known = (true, ignores);
                } else if !known.0 {
                    known.1 |= ignores;
                }
            }
        }
        // From the top down: a folder's key needs the rules above it.
        let mut dirs: Vec<_> = by_path.into_iter().collect();
        dirs.sort_by_key(|(p, _)| p.components().count());
        let mut rules = Self::default();
        for (dir, (_, ignores)) in dirs {
            let key = rules.key(&dir);
            *rules.ignores.entry(key).or_insert(false) |= ignores;
        }
        rules
    }

    /// What to compare a path by: equal for two paths exactly when they
    /// are the same place on disk.
    pub fn key(&self, path: &Path) -> Vec<u8> {
        let mut key = Vec::new();
        let mut ignores = false;
        for part in path.components() {
            // The rule of the folder this part is in.
            ignores = self.ignores.get(&key).copied().unwrap_or(ignores);
            if !key.is_empty() && key != b"/" {
                key.push(b'/');
            }
            if ignores {
                key.extend(fold_name(part.as_os_str()));
            } else {
                key.extend(part.as_os_str().as_encoded_bytes());
            }
        }
        key
    }
}

#[cfg(unix)]
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_disk(_: &Path, _: &Path) -> bool {
    true
}

/// One character for one, as file servers do it ("ß" is not "ss").
fn fold(c: char) -> char {
    fn single(mut it: impl Iterator<Item = char>, or: char) -> char {
        match (it.next(), it.next()) {
            (Some(c), None) => c,
            _ => or,
        }
    }
    let upper = single(c.to_uppercase(), c);
    single(upper.to_lowercase(), upper)
}

/// One entry of an archive listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Member {
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
}

/// The first two members that would land on the same file when case is
/// ignored. Folders merge, and an exact repeat of a name isn't counted (the
/// extractor handles those the same way on every disk).
pub(crate) fn case_clash(members: &[Member]) -> Option<(PathBuf, PathBuf)> {
    let mut seen: HashMap<Vec<u8>, (PathBuf, bool)> = HashMap::new();
    for m in members {
        // The parts that place it below the output folder.
        let parts: Vec<_> = m
            .path
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .collect();
        let mut path = PathBuf::new();
        for (i, part) in parts.iter().enumerate() {
            path.push(part);
            let is_dir = m.is_dir || i + 1 < parts.len();
            match seen.get(&folded(&path)) {
                None => {
                    seen.insert(folded(&path), (path.clone(), is_dir));
                }
                Some((other, other_dir)) => {
                    if !(is_dir && *other_dir) && *other != path {
                        return Some((other.clone(), path));
                    }
                }
            }
        }
    }
    None
}

/// Reads `7z l -slt -ba`: blocks of `Key = value` lines, one per entry.
pub(crate) fn parse_7z_listing(text: &str) -> Vec<Member> {
    let mut members: Vec<Member> = Vec::new();
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("Path = ") {
            members.push(Member {
                path: path.into(),
                is_dir: false,
                is_link: false,
            });
            continue;
        }
        let (Some(last), Some((key, value))) = (members.last_mut(), line.split_once(" = ")) else {
            continue;
        };
        match key {
            "Folder" => last.is_dir |= value == "+",
            "Symbolic Link" => last.is_link |= !value.is_empty(),
            // "D drwxr-xr-x", "A lrwxrwxrwx", or only the second part.
            "Attributes" | "Mode" => {
                last.is_dir |= key == "Attributes" && value.starts_with('D');
                last.is_link |= value
                    .rsplit(' ')
                    .next()
                    .is_some_and(|m| m.starts_with("lrw"));
            }
            _ => {}
        }
    }
    members
}

/// Reads the names `tar -v` prints: one per line, folders ending in `/`.
pub(crate) fn parse_tar_listing(bytes: &[u8]) -> Vec<Member> {
    bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| Member {
            path: bytes_to_path(l),
            is_dir: l.ends_with(b"/"),
            is_link: false,
        })
        .collect()
}

#[cfg(unix)]
fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes).into()
}

#[cfg(not(unix))]
fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    String::from_utf8_lossy(bytes).into_owned().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clash(names: &[&str]) -> Option<(PathBuf, PathBuf)> {
        case_clash(&parse_tar_listing(names.join("\n").as_bytes()))
    }

    fn pair(a: &str, b: &str) -> Option<(PathBuf, PathBuf)> {
        Some((a.into(), b.into()))
    }

    #[test]
    fn names_differing_only_by_case_clash() {
        assert_eq!(clash(&["README", "readme"]), pair("README", "readme"));
        assert_eq!(clash(&["d/A", "D/a"]), pair("d/A", "D/a"));
        assert_eq!(clash(&["./É.txt", "é.txt"]), pair("É.txt", "é.txt"));
        // A file where the other needs a folder.
        assert_eq!(clash(&["Sub", "sub/x"]), pair("Sub", "sub"));
        assert_eq!(clash(&["Sub/", "sub"]), pair("Sub", "sub"));
    }

    #[test]
    fn folders_merge_and_exact_repeats_are_fine() {
        assert_eq!(clash(&["Show/", "Show/a", "show/", "show/b"]), None);
        assert_eq!(clash(&["a", "a", "./a", "b"]), None);
        assert_eq!(clash(&["Straße", "STRASSE"]), None);
    }

    #[test]
    fn reads_7z_listings_of_folders_and_files() {
        let text = "Path = d\nFolder = +\n\nPath = d/A = b\nFolder = -\nSize = 3\n\n\
                    Path = e\nSize = 0\nAttributes = D drwxr-xr-x\n\nPath = f\nAttributes = A -rw\n";
        let got: Vec<_> = parse_7z_listing(text)
            .into_iter()
            .map(|m| (m.path.display().to_string(), m.is_dir))
            .collect();
        let want = [("d", true), ("d/A = b", false), ("e", true), ("f", false)];
        assert_eq!(got, want.map(|(p, d)| (p.to_owned(), d)));
    }

    #[test]
    fn reads_links_in_7z_listings() {
        let text = "Path = tar\nMode = lrwxrwxrwx\n\nPath = zip\nAttributes = A lrwxrwxrwx\n\n\
                    Path = rar\nSymbolic Link = x\n\nPath = f\nMode = -rw-r--r--\n\
                    Symbolic Link = \nAttributes = A -rw-r--r--\n";
        let got: Vec<_> = parse_7z_listing(text).iter().map(|m| m.is_link).collect();
        assert_eq!(got, [true, true, true, false]);
    }

    #[test]
    fn paths_compare_by_the_rules_of_their_disk() {
        let same = |rules: &CaseRules, a: &str, b: &str| {
            rules.key(Path::new(a)) == rules.key(Path::new(b))
        };
        // A normal disk with a share mounted inside, and the reverse. None
        // of these exist, so nothing above them is taken to be like them.
        let outer = Path::new("/none/Pack");
        let inner = Path::new("/none/Pack/Sub");
        let r = CaseRules::new([(outer, false), (inner, true)].into_iter());
        assert!(!same(&r, "/none/Pack/a", "/none/Pack/A"));
        assert!(!same(&r, "/none/Pack/Sub", "/none/Pack/sub"));
        assert!(same(&r, "/none//Pack/Sub/ÀB/c", "/none/Pack/Sub/àb/C"));
        let r = CaseRules::new([(inner, false), (outer, true)].into_iter());
        assert!(same(&r, "/none/Pack/a", "/none/Pack/A"));
        // Another spelling of the inner folder is still that folder.
        assert!(same(&r, "/none/Pack/Sub/x", "/none/Pack/sUB/x"));
        assert!(!same(&r, "/none/Pack/Sub/x", "/none/Pack/Sub/X"));
        assert!(!same(&r, "/none/pack", "/none/Pack"));
    }
}

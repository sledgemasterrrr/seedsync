//! The result of scanning a folder, on the seedbox or locally.
//!
//! A scan returns the top-level entries of the folder, sorted by name, each
//! with its children. A folder's size is the sum of the files inside it, as
//! in SeedSync v0.8.6.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One file or folder found by a scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedFile {
    /// Name, not a path.
    pub name: String,
    /// True for a folder.
    pub is_dir: bool,
    /// Size in bytes. For a folder, the total of all files inside it.
    pub size: u64,
    /// Last modification time, Unix seconds.
    pub modified: Option<i64>,
    /// Children of a folder, sorted by name. Empty for a file.
    pub children: Vec<ScannedFile>,
}

impl ScannedFile {
    /// A file with no children.
    pub fn file(name: impl Into<String>, size: u64, modified: Option<i64>) -> Self {
        Self {
            name: name.into(),
            is_dir: false,
            size,
            modified,
            children: Vec::new(),
        }
    }

    /// A folder. Its size is computed from the children, which are sorted.
    pub fn dir(name: impl Into<String>, modified: Option<i64>, mut children: Vec<Self>) -> Self {
        children.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            name: name.into(),
            is_dir: true,
            // Saturating: a bogus size from a server must not wrap or panic.
            size: children.iter().fold(0u64, |t, c| t.saturating_add(c.size)),
            modified,
            children,
        }
    }

    /// Finds a descendant by a `/`-separated path relative to this entry.
    pub fn find(&self, path: &str) -> Option<&ScannedFile> {
        let mut cur = self;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            cur = cur.children.iter().find(|c| c.name == part)?;
        }
        Some(cur)
    }
}

/// One line of a flat listing, as a remote `find` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatEntry {
    /// Path relative to the scanned folder, `/`-separated, no leading `./`.
    pub path: String,
    /// True for a folder.
    pub is_dir: bool,
    /// Size in bytes (ignored for folders).
    pub size: u64,
    /// Last modification time, Unix seconds.
    pub modified: Option<i64>,
}

#[derive(Default)]
struct Node {
    is_dir: bool,
    size: u64,
    modified: Option<i64>,
    children: BTreeMap<String, Node>,
}

impl Node {
    fn into_scanned(self, name: String) -> ScannedFile {
        if self.is_dir {
            let children = self
                .children
                .into_iter()
                .map(|(n, c)| c.into_scanned(n))
                .collect();
            ScannedFile::dir(name, self.modified, children)
        } else {
            ScannedFile::file(name, self.size, self.modified)
        }
    }
}

/// Deepest folder nesting kept from a listing. Real downloads are a few
/// levels deep; the cap stops a broken or hostile listing from building a
/// tree deep enough to overflow the stack when it is walked.
pub const MAX_DEPTH: usize = 256;

/// Builds the top-level entries from a flat listing in any order.
///
/// Paths holding a `..` part or nested deeper than [`MAX_DEPTH`] are left
/// out: a scan never lists them, so they can only come from a bad listing.
///
/// A path whose parent folder is missing from the listing gets that folder
/// added. If a name shows up as a file and later as a folder (it changed
/// while being scanned), the folder wins.
pub fn build_tree(entries: impl IntoIterator<Item = FlatEntry>) -> Vec<ScannedFile> {
    let mut root = Node {
        is_dir: true,
        ..Node::default()
    };
    for entry in entries {
        let parts: Vec<&str> = entry
            .path
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect();
        if parts.len() > MAX_DEPTH || parts.contains(&"..") {
            continue;
        }
        let Some((last, parents)) = parts.split_last() else {
            continue;
        };
        let mut cur = &mut root;
        for part in parents {
            cur = cur.children.entry((*part).to_owned()).or_default();
            cur.is_dir = true;
        }
        let node = cur.children.entry((*last).to_owned()).or_default();
        if entry.is_dir {
            node.is_dir = true;
        } else if node.children.is_empty() && !node.is_dir {
            node.size = entry.size;
        }
        node.modified = entry.modified;
    }
    root.children
        .into_iter()
        .map(|(n, c)| c.into_scanned(n))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &str, is_dir: bool, size: u64) -> FlatEntry {
        FlatEntry {
            path: path.into(),
            is_dir,
            size,
            modified: Some(1),
        }
    }

    #[test]
    fn builds_sorted_tree_with_folder_sizes() {
        let tree = build_tree([
            e("b.mkv", false, 100),
            e("a", true, 4096),
            e("a/z.txt", false, 5),
            e("a/sub", true, 4096),
            e("a/sub/x.rar", false, 7),
            e("a/empty", true, 4096),
        ]);
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].name, "a");
        assert_eq!(
            tree[0].size, 12,
            "folder size is the sum of files, not inode size"
        );
        let names: Vec<_> = tree[0].children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["empty", "sub", "z.txt"]);
        assert_eq!(tree[0].find("empty").unwrap().size, 0);
        assert!(tree[0].find("empty").unwrap().is_dir);
        assert_eq!(tree[0].find("sub/x.rar").unwrap().size, 7);
        assert_eq!(tree[1], ScannedFile::file("b.mkv", 100, Some(1)));
    }

    #[test]
    fn order_of_lines_does_not_matter() {
        let a = build_tree([e("d", true, 0), e("d/f", false, 3)]);
        let b = build_tree([e("d/f", false, 3), e("d", true, 0)]);
        assert_eq!(a, b);
    }

    #[test]
    fn missing_parent_folders_are_created() {
        let tree = build_tree([e("x/y/z", false, 9)]);
        assert_eq!(tree[0].name, "x");
        assert!(tree[0].is_dir);
        assert_eq!(tree[0].size, 9);
        assert_eq!(tree[0].modified, None);
    }

    #[test]
    fn leading_dot_and_empty_paths_are_ignored() {
        let tree = build_tree([e("./a", false, 1), e("", false, 5), e(".", true, 0)]);
        assert_eq!(tree, vec![ScannedFile::file("a", 1, Some(1))]);
    }

    #[test]
    fn names_sort_by_code_point_like_python() {
        let tree = build_tree([
            e("b", false, 0),
            e("B", false, 0),
            e("a", false, 0),
            e("É", false, 0),
        ]);
        let names: Vec<_> = tree.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["B", "a", "b", "É"]);
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    fn check(files: &[ScannedFile], depth: usize) -> Result<(), TestCaseError> {
        prop_assert!(depth <= MAX_DEPTH);
        for w in files.windows(2) {
            prop_assert!(w[0].name < w[1].name, "children sorted and unique");
        }
        for f in files {
            prop_assert!(!f.name.is_empty() && f.name != "." && f.name != "..");
            prop_assert!(!f.name.contains('/'));
            prop_assert!(f.is_dir || f.children.is_empty());
            check(&f.children, depth + 1)?;
        }
        Ok(())
    }

    fn entry() -> impl Strategy<Value = FlatEntry> {
        (
            "[a./]{0,12}|\\PC{0,20}",
            any::<bool>(),
            any::<u64>(),
            any::<Option<i64>>(),
        )
            .prop_map(|(path, is_dir, size, modified)| FlatEntry {
                path,
                is_dir,
                size,
                modified,
            })
    }

    proptest! {
        /// Any listing, however broken (huge sizes, `..`, empty parts),
        /// gives a well-formed tree without panicking.
        #[test]
        fn any_listing_builds_a_sound_tree(entries in prop::collection::vec(entry(), 0..40)) {
            let tree = build_tree(entries);
            check(&tree, 0)?;
        }

        /// Every plain file in a listing can be found again in the tree.
        #[test]
        fn files_are_found_again(paths in prop::collection::btree_set("[a-c]{1,2}(/[a-c]{1,2}){0,3}", 1..20)) {
            let entries: Vec<FlatEntry> = paths.iter().map(|p| FlatEntry {
                path: p.clone(), is_dir: false, size: 1, modified: None,
            }).collect();
            let root = ScannedFile::dir("root", None, build_tree(entries));
            for p in &paths {
                prop_assert!(root.find(p).is_some(), "lost {}", p);
            }
        }
    }

    #[test]
    fn very_deep_listing_is_cut_off() {
        let deep = vec!["d"; 100_000].join("/");
        let tree = build_tree([FlatEntry {
            path: deep,
            is_dir: false,
            size: 1,
            modified: None,
        }]);
        assert!(tree.is_empty());
    }

    #[test]
    fn huge_sizes_saturate() {
        let tree = build_tree([
            FlatEntry {
                path: "d/a".into(),
                is_dir: false,
                size: u64::MAX,
                modified: None,
            },
            FlatEntry {
                path: "d/b".into(),
                is_dir: false,
                size: u64::MAX,
                modified: None,
            },
        ]);
        assert_eq!(tree[0].size, u64::MAX);
    }
}

//! Seedbox scan output (both formats) and building the file tree from it.
#![no_main]
use libfuzzer_sys::fuzz_target;
use seedsync_remote::remote_scan::{parse_find_stat, parse_gnu_find};

fuzz_target!(|data: &[u8]| {
    let (gnu, _) = parse_gnu_find(data);
    let (stat, _) = parse_find_stat(data);
    for entries in [gnu, stat] {
        for f in seedsync_core::scan::build_tree(entries) {
            assert!(!f.name.is_empty() && f.name != "." && f.name != "..");
            assert!(!f.name.contains('/'));
        }
    }
});

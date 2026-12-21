//! Auto-queue patterns matched against file names. The first byte splits
//! the input into a pattern and a name.
#![no_main]
use libfuzzer_sys::fuzz_target;
use seedsync_core::AutoQueuePattern;

fuzz_target!(|data: &[u8]| {
    let Some((&cut, rest)) = data.split_first() else {
        return;
    };
    let text = String::from_utf8_lossy(rest);
    let cut = (cut as usize).min(text.len());
    let cut = (0..=cut).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
    let (pattern, name) = text.split_at(cut);
    if let Ok(p) = AutoQueuePattern::new(pattern) {
        let _ = p.matches(name);
    }
});

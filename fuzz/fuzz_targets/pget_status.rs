//! lftp's `.lftp-pget-status` files, read by the local scan and by the
//! built-in downloader when it resumes.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = seedsync_remote::local_scan::pget_status_size(&text);
    seedsync_transfer::sftp::fuzzing::status(&text);
});

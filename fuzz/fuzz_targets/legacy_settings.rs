//! A v0.8.6 `settings.cfg`, with a known password that must never appear
//! in a warning.
#![no_main]
use libfuzzer_sys::fuzz_target;

const SECRET: &str = "Zq9SECRETvalue";

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = seedsync_store::legacy::fuzzing::settings(&text);
    let with_password = format!("[Lftp]\nremote_password = {SECRET}\n{text}");
    for w in seedsync_store::legacy::fuzzing::settings(&with_password) {
        assert!(!w.contains(SECRET), "password leaked: {w}");
    }
});

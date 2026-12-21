//! Setting values as typed in the web UI: `section`, `key` and `value`
//! separated by NUL bytes.
#![no_main]
use libfuzzer_sys::fuzz_target;
use seedsync_core::Settings;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let mut parts = text.splitn(3, '\0');
    let (Some(section), Some(key), Some(value)) = (parts.next(), parts.next(), parts.next()) else {
        return;
    };
    let mut settings = Settings::default();
    if settings.set(section, key, value).is_ok() {
        // A stored value reads back and passes the same checks again.
        let stored = settings.get(section, key).unwrap_or_default();
        assert!(settings.clone().set(section, key, &stored).is_ok());
    }
});

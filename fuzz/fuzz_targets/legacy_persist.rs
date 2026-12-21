//! v0.8.6 `controller.persist` and `autoqueue.persist` files.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    seedsync_store::legacy::fuzzing::persist(&String::from_utf8_lossy(data));
});

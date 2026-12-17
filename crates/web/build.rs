//! Tells the crate whether a built web UI (`ui/dist`) is there to embed, and
//! rebuilds it when the UI is rebuilt. Without one, the server shows a page
//! explaining how to build it, so Rust-only builds and tests still work.

use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let dist = manifest.join("../../ui/dist");
    println!("cargo:rerun-if-changed={}", dist.display());
    let built = dist.join("index.html").is_file();
    println!("cargo:rustc-env=SEEDSYNC_UI_BUILT={}", u8::from(built));
}

//! Core types shared by every SeedSync crate.
//!
//! This crate has no I/O. It holds the file model and file states, the rules for
//! which commands are allowed in which state, auto-queue pattern matching and
//! the settings types with their validation.

pub mod autoqueue;
pub mod backoff;
pub mod file;
pub mod model;
pub mod pattern;
pub mod scan;
pub mod settings;

pub use autoqueue::{Decision, DownloadHistory};
pub use backoff::Backoff;
pub use file::{Command, CommandError, FileState, ModelError, ModelFile};
pub use model::{ActiveTransfer, ModelInputs, build_model, is_archive_name};
pub use pattern::{AutoQueuePattern, PatternError};
pub use scan::{FlatEntry, ScannedFile, build_tree};
pub use settings::{Secret, SettingError, Settings, TransferEngine};

/// The version of this SeedSync build, taken from the workspace `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The product name shown in logs and the UI.
pub const APP_NAME: &str = "SeedSync Revamped";

/// Hidden folders that extractions are unpacked into before being moved
/// into place. Local scans and extraction planning skip them.
pub const STAGING_PREFIX: &str = ".seedsync-extract-";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!VERSION.is_empty());
        assert_eq!(VERSION.split('.').count(), 3, "version should be semver");
    }
}

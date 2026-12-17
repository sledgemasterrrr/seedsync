//! Core types shared by every SeedSync crate.
//!
//! This crate has no I/O. It will hold the file model, file states, events and
//! settings types (plan section 2).

/// The version of this SeedSync build, taken from the workspace `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The product name shown in logs and the UI.
pub const APP_NAME: &str = "SeedSync";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!VERSION.is_empty());
        assert_eq!(VERSION.split('.').count(), 3, "version should be semver");
    }
}

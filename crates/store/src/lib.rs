//! Persistent storage for SeedSync state and settings.
//!
//! Planned (section 2): SQLite store in write-ahead-log mode, and a one-time
//! importer for legacy `settings.cfg`, `controller.persist` and `autoqueue.persist`.

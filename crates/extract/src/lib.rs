//! Archive extraction.
//!
//! SeedSync v0.8.6 used `patool`, which picked a different program for each
//! format. Here one program does nearly all of it: 7-Zip (`7z` from the
//! Debian/Ubuntu `7zip` package with `7zip-rar`, or the official `7zz`),
//! which reads rar (v4 and v5), zip, 7z, tar, gz, bz2 and xz, reports
//! progress, and keeps entries inside the output folder (`../` and absolute
//! paths are cut back). Compressed tarballs (`.tar.gz`, `.tgz`, ...) go
//! through `tar` so they unpack in one step, as before.
//!
//! Where things go matches v0.8.6: a single archive is unpacked into the
//! output folder; archives inside a folder are unpacked into the same
//! sub-folder under the output folder. Only the first part of a split
//! archive is opened; 7-Zip reads the other parts from it.

mod links;
mod marks;
mod moves;
mod names;
mod plan;
mod run;
mod staging;

pub use plan::{Job, is_archive_path, plan};
pub use run::{ExtractError, Extractor};
pub use staging::{kept_error, kept_files_in};

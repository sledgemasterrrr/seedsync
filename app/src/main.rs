//! SeedSync entry point.
//!
//! For now this only reports its version. Startup, logging, signal handling and
//! the health check arrive as the plan's sections land.

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None | Some("--version" | "-V") => {
            println!("{} {}", seedsync_core::APP_NAME, seedsync_core::VERSION);
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") => {
            println!(
                "{} {}\n\nThe Rust rewrite is in progress. Options:\n  -V, --version  Print version\n  -h, --help     Print this help",
                seedsync_core::APP_NAME,
                seedsync_core::VERSION
            );
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other} (try --help)");
            ExitCode::from(2)
        }
    }
}

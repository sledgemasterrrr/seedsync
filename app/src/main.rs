//! SeedSync entry point.
//!
//! The full service arrives as the plan's sections land. For now the binary
//! can report its version and import settings and state from SeedSync v0.8.6,
//! so an import can be checked against a real config folder.

use seedsync_core::Settings;
use seedsync_store::{FileList, Store};
use std::path::PathBuf;
use std::process::ExitCode;

const HELP: &str = "\
Usage:
  seedsync --version
  seedsync import-legacy --from <OLD_CONFIG_DIR> --config-dir <NEW_CONFIG_DIR>

Commands:
  import-legacy   Import settings.cfg, controller.persist and autoqueue.persist
                  from SeedSync v0.8.6 into the new database. The old files are
                  only read, never changed.

Options:
  -V, --version   Print version
  -h, --help      Print this help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("--version" | "-V") => {
            println!("{} {}", seedsync_core::APP_NAME, seedsync_core::VERSION);
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") => {
            println!(
                "{} {}\n\n{HELP}",
                seedsync_core::APP_NAME,
                seedsync_core::VERSION
            );
            ExitCode::SUCCESS
        }
        Some("import-legacy") => match import_legacy(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("error: {msg}");
                ExitCode::FAILURE
            }
        },
        Some(other) => {
            eprintln!("unknown argument: {other} (try --help)");
            ExitCode::from(2)
        }
    }
}

fn import_legacy(args: &[String]) -> Result<(), String> {
    let mut from: Option<PathBuf> = None;
    let mut config_dir: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let slot = match arg.as_str() {
            "--from" => &mut from,
            "--config-dir" => &mut config_dir,
            other => return Err(format!("unknown option {other} (try --help)")),
        };
        *slot = Some(
            it.next()
                .ok_or_else(|| format!("{arg} needs a folder"))?
                .into(),
        );
    }
    let from = from.ok_or("--from is required")?;
    let config_dir = config_dir.ok_or("--config-dir is required")?;
    if !from.is_dir() {
        return Err(format!("{} is not a folder", from.display()));
    }

    let (mut store, open) = Store::open(&config_dir).map_err(|e| e.to_string())?;
    if let Some(moved) = open.moved_damaged_db_to {
        println!(
            "note: the existing database was damaged and was moved to {}",
            moved.display()
        );
    }
    let report = store.import_legacy(&from).map_err(|e| e.to_string())?;
    if report.found_nothing() {
        return Err(format!(
            "no SeedSync v0.8.6 files found in {}",
            from.display()
        ));
    }

    println!("Imported from {}", from.display());
    println!(
        "  settings:   {} values{}",
        report.settings_imported,
        if report.settings_found {
            ""
        } else {
            " (settings.cfg not found)"
        }
    );
    println!("  downloaded: {} files", report.downloaded);
    println!("  extracted:  {} files", report.extracted);
    println!("  patterns:   {}", report.patterns);
    for w in &report.warnings {
        println!("  warning: {w}");
    }

    let (settings, _) = store.load_settings().map_err(|e| e.to_string())?;
    println!("\nSettings now in {}:", config_dir.display());
    let mut last = "";
    for (section, key, value) in settings.entries() {
        if section != last {
            println!("  [{section}]");
            last = section;
        }
        let shown = if Settings::is_secret(section, key) && !value.is_empty() {
            "********".to_owned()
        } else {
            value
        };
        println!("    {key} = {shown}");
    }
    let missing = settings.missing_required();
    if !missing.is_empty() {
        println!("\nStill to fill in:");
        for (section, key) in missing {
            println!("  {section}.{key}");
        }
    }
    let total = store
        .files(FileList::Downloaded)
        .map_err(|e| e.to_string())?
        .len();
    println!("\nDatabase holds {total} downloaded file names.");
    Ok(())
}

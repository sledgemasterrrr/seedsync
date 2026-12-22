//! SeedSync entry point: runs the service (supervisor plus web UI), or
//! imports settings and state from SeedSync v0.8.6, or times the two
//! download engines against the seedbox.

mod bench;
mod health;
mod own_folder;
mod owner;
mod password;
mod probe;
mod run;

use seedsync_core::Settings;
use seedsync_store::{FileList, Store};
use std::path::PathBuf;
use std::process::ExitCode;

const HELP: &str = "\
Usage:
  seedsync [run] [--config-dir <DIR>]
  seedsync import-legacy --from <OLD_CONFIG_DIR> --config-dir <NEW_CONFIG_DIR>
  seedsync benchmark <NAME>... [--runs <N>] [--connections <LIST>] [--parallel <LIST>] [--dir <DIR>]
  seedsync healthcheck [--config-dir <DIR>]
  seedsync set-password [--config-dir <DIR>]
  seedsync --version

Commands:
  run             Start SeedSync and its web UI (the default). The config
                  folder is --config-dir, else $SEEDSYNC_CONFIG_DIR, else
                  /config when it exists (Docker), else ~/.config/seedsync.
                  A SeedSync v0.8.6 settings.cfg found there is imported on
                  first start; the old files are kept as they are.
  import-legacy   Import settings.cfg, controller.persist and autoqueue.persist
                  from SeedSync v0.8.6 into the new database. The old files are
                  only read, never changed.
  benchmark       Download seedbox files or folders with lftp and with
                  SeedSync's own downloader at several settings and compare
                  their speed (seedsync benchmark --help for details).
  healthcheck     Exit 0 if the web UI of a running SeedSync answers (used by
                  the Docker image's health check).
  set-password    Set the web UI password (read from standard input). Takes
                  effect when SeedSync next starts.

Environment:
  SEEDSYNC_BIND   Address the web UI listens on (default 127.0.0.1, this
                  computer only; the Docker image sets 0.0.0.0)
  SEEDSYNC_WEB_PASSWORD
                  Web UI password, applied on every start (at least 8
                  characters). Without it, the first start makes one up and
                  prints it to the log once
  SEEDSYNC_DEFAULT_LOCAL_PATH
                  Download folder to use when none is set yet (the Docker
                  image sets /downloads)
  RUST_LOG        Log detail, for example debug

Options:
  -V, --version   Print version
  -h, --help      Print this help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("run" | "--config-dir") => {
            let rest = if args.first().map(String::as_str) == Some("run") {
                &args[1..]
            } else {
                &args[..]
            };
            match run::main(rest) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("--version" | "-V") => {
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
        Some("benchmark") => {
            if args[1..].iter().any(|a| a == "--help" || a == "-h") {
                println!("{}", bench::HELP);
                return ExitCode::SUCCESS;
            }
            match bench::main(&args[1..]) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("set-password") => match password::main(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("error: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("healthcheck") => match health::main(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("unhealthy: {msg}");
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

    let result = import_into(&from, &config_dir);
    owner::match_config_owner(&config_dir);
    result
}

fn import_into(from: &std::path::Path, config_dir: &std::path::Path) -> Result<(), String> {
    let (mut store, open) = Store::open(config_dir).map_err(|e| e.to_string())?;
    if let Some(moved) = open.moved_damaged_db_to {
        println!(
            "note: the existing database was damaged and was moved to {}",
            moved.display()
        );
    }
    let report = store.import_legacy(from).map_err(|e| e.to_string())?;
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

//! The web UI password: made up on first start, set from
//! `SEEDSYNC_WEB_PASSWORD`, or changed with `seedsync set-password`.

use seedsync_store::Store;
use seedsync_supervisor::{WEB_PASSWORD_HASH, WEB_PASSWORD_TEMPORARY};
use seedsync_web::Auth;
use seedsync_web::auth::{check_new_password, generate_password, hash_password, verify_password};
use std::io::BufRead;
use tracing::{info, warn};

/// Environment variable that sets the web UI password on every start.
pub const ENV: &str = "SEEDSYNC_WEB_PASSWORD";

/// The login for this start. Order: `SEEDSYNC_WEB_PASSWORD` if set, else
/// the saved password, else a new random one printed once to the log.
pub fn load(store: &mut Store) -> Result<Auth, String> {
    let saved = store.value(WEB_PASSWORD_HASH).map_err(|e| e.to_string())?;
    if let Some(password) = std::env::var(ENV).ok().filter(|p| !p.is_empty()) {
        check_new_password(&password).map_err(|e| format!("{ENV}: {e}"))?;
        if let Some(hash) = saved.as_deref().filter(|h| verify_password(&password, h)) {
            return Ok(Auth::new(hash.to_owned(), false));
        }
        let hash = hash_password(&password)?;
        save(store, &hash, false)?;
        info!("web UI password set from {ENV}");
        return Ok(Auth::new(hash, false));
    }
    if let Some(hash) = saved {
        let temporary = store
            .value(WEB_PASSWORD_TEMPORARY)
            .map_err(|e| e.to_string())?
            .is_some();
        if temporary {
            warn!(
                "the web UI still uses the password made up on first start; log in and pick your own (Settings, Login)"
            );
        }
        return Ok(Auth::new(hash, temporary));
    }
    let password = generate_password();
    let hash = hash_password(&password)?;
    save(store, &hash, true)?;
    // Straight to the console (and so `docker logs`), not the in-app log.
    eprintln!(
        "\n================================================================\n\
         SeedSync web UI password (made up on first start): {password}\n\
         Log in with it, then pick your own under Settings > Login.\n\
         Lost it? Run `seedsync set-password` (Docker: docker exec -it\n\
         <container> seedsync set-password) or set {ENV}.\n\
         ================================================================\n"
    );
    info!("made up a web UI password and printed it above; it is shown only once");
    Ok(Auth::new(hash, true))
}

fn save(store: &mut Store, hash: &str, temporary: bool) -> Result<(), String> {
    store
        .set_value(WEB_PASSWORD_HASH, hash)
        .map_err(|e| format!("could not save the web UI password: {e}"))?;
    let r = if temporary {
        store.set_value(WEB_PASSWORD_TEMPORARY, "1")
    } else {
        store.remove_value(WEB_PASSWORD_TEMPORARY)
    };
    r.map_err(|e| format!("could not save the web UI password: {e}"))
}

/// `seedsync set-password [--config-dir DIR]`: reads a new password from
/// standard input (twice when it is a terminal) and saves it. A running
/// SeedSync picks it up on its next start.
pub fn main(args: &[String]) -> Result<(), String> {
    let config_dir = crate::run::config_dir(args)?;
    if !crate::owner::db_exists(&config_dir) {
        return Err(format!(
            "no SeedSync database in {}; start SeedSync once first",
            config_dir.display()
        ));
    }
    let stdin = std::io::stdin();
    let interactive = std::io::IsTerminal::is_terminal(&stdin);
    let mut lines = stdin.lock().lines();
    let mut read = |prompt: &str| -> Result<String, String> {
        if interactive {
            eprint!("{prompt}");
        }
        lines
            .next()
            .ok_or("no password given")?
            .map_err(|e| e.to_string())
    };
    // Hide what is typed (stty is part of coreutils, in every image).
    let echo = |on: bool| {
        if interactive {
            let _ = std::process::Command::new("stty")
                .arg(if on { "echo" } else { "-echo" })
                .stdin(std::process::Stdio::inherit())
                .status();
            if on {
                eprintln!();
            }
        }
    };
    echo(false);
    let entered = read("New web UI password: ").and_then(|first| {
        if interactive {
            eprintln!();
            if read("Again: ")? != first {
                return Err("the two passwords don't match".into());
            }
        }
        Ok(first)
    });
    echo(true);
    let password = entered?;
    check_new_password(&password)?;
    let hash = hash_password(&password)?;
    let result = Store::open(&config_dir)
        .map_err(|e| e.to_string())
        .and_then(|(mut store, _)| save(&mut store, &hash, false));
    // Run as root in Docker: keep the database SeedSync's own.
    crate::owner::match_config_owner(&config_dir);
    result?;
    println!("Saved. Restart SeedSync to use the new password.");
    Ok(())
}

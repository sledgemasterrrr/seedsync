//! `seedsync run`: the long-running service.

use seedsync_store::Store;
use seedsync_supervisor::{LftpBackend, SupervisorConfig};
use seedsync_web::{AppState, DebugSwitch, LogBuffer};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, reload};

pub(crate) fn config_dir(args: &[String]) -> Result<PathBuf, String> {
    match args {
        [] => {}
        [flag, dir] if flag == "--config-dir" => return Ok(PathBuf::from(dir)),
        [flag] if flag == "--config-dir" => return Err("--config-dir needs a folder".into()),
        [other, ..] => return Err(format!("unknown option {other} (try --help)")),
    }
    if let Some(dir) = std::env::var_os("SEEDSYNC_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Ok(dir.into());
    }
    let docker = PathBuf::from("/config");
    if docker.is_dir() {
        return Ok(docker);
    }
    let home = std::env::var_os("HOME").ok_or("no --config-dir given and $HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/seedsync"))
}

pub fn main(args: &[String]) -> Result<(), String> {
    let config_dir = config_dir(args)?;
    let logs = LogBuffer::new(5000);
    // RUST_LOG wins; otherwise "info", raised to "debug" once the settings
    // are loaded if General.debug is on.
    let from_env = EnvFilter::try_from_default_env().ok();
    let (filter, filter_handle) =
        reload::Layer::new(from_env.clone().unwrap_or_else(|| EnvFilter::new("info")));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(false))
        .with(logs.layer())
        .init();
    let debug_logs = DebugSwitch::new(move |on| {
        if from_env.is_none() {
            let filter = if on { DEBUG_FILTER } else { "info" };
            let _ = filter_handle.reload(EnvFilter::new(filter));
        }
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("could not start: {e}"))?;
    runtime.block_on(serve(config_dir, logs, debug_logs))
}

/// Debug output for SeedSync itself; libraries stay at info so the log
/// isn't flooded with SSH packet traces.
const DEBUG_FILTER: &str = "info,seedsync=debug,seedsync_core=debug,seedsync_store=debug,seedsync_remote=debug,seedsync_transfer=debug,seedsync_supervisor=debug,seedsync_web=debug";

async fn serve(
    config_dir: PathBuf,
    logs: LogBuffer,
    debug_logs: DebugSwitch,
) -> Result<(), String> {
    info!(version = seedsync_core::VERSION, config = %config_dir.display(), "starting SeedSync");
    let (mut store, report) = Store::open(&config_dir).map_err(|e| e.to_string())?;
    if let Some(moved) = report.moved_damaged_db_to {
        warn!(moved_to = %moved.display(), "the database was damaged; started a fresh one");
    }
    if config_dir.join("settings.cfg").is_file() && !store.legacy_import_done().unwrap_or(true) {
        match store.import_legacy(&config_dir) {
            Ok(r) => info!(
                settings = r.settings_imported,
                downloaded = r.downloaded,
                patterns = r.patterns,
                "imported settings and history from SeedSync v0.8.6 (old files left as they were)"
            ),
            Err(e) => error!(error = %e, "could not import the old SeedSync settings"),
        }
    }
    let (mut settings, _) = store.load_settings().map_err(|e| e.to_string())?;
    // The Docker image points a fresh install at its /downloads volume.
    if settings.lftp.local_path.is_empty()
        && let Some(dir) = std::env::var("SEEDSYNC_DEFAULT_LOCAL_PATH")
            .ok()
            .filter(|d| !d.is_empty())
    {
        settings.lftp.local_path = dir;
        if let Err(e) = store.save_settings(&settings) {
            warn!(error = %e, "could not save the default download folder");
        }
    }
    debug_logs.set(settings.general.debug);
    let port = settings.web.port.get();
    let bind: IpAddr = match std::env::var("SEEDSYNC_BIND") {
        Ok(v) if !v.is_empty() => v
            .parse()
            .map_err(|_| format!("SEEDSYNC_BIND '{v}' is not an IP address"))?,
        // This computer only unless asked; the Docker image sets 0.0.0.0.
        _ => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    if bind.is_loopback() {
        info!(
            "the web UI only answers on this computer; set SEEDSYNC_BIND=0.0.0.0 to open it from others"
        );
    }
    let auth = crate::password::load(&mut store)?;

    let backend = LftpBackend {
        known_hosts: config_dir.join("known_hosts"),
    };
    let supervisor = seedsync_supervisor::spawn(store, backend, SupervisorConfig::default());
    let state = AppState {
        supervisor: supervisor.clone(),
        logs,
        config_dir: Some(Arc::new(config_dir)),
        hosts: seedsync_web::HostCheck::new(&settings.web.allowed_hosts),
        auth,
        listen: Some(SocketAddr::new(bind, port)),
        debug_logs,
    };

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let mut web = tokio::spawn(seedsync_web::serve(
        SocketAddr::new(bind, port),
        state,
        async {
            let _ = stop_rx.await;
        },
    ));
    tokio::select! {
        () = shutdown_signal() => info!("shutting down"),
        r = &mut web => {
            // The web server only returns early on an error (port in use).
            let msg = match r {
                Ok(Err(e)) => format!("web UI could not start on port {port}: {e}"),
                _ => "web UI stopped unexpectedly".into(),
            };
            supervisor.shutdown().await;
            return Err(msg);
        }
    }
    let _ = stop_tx.send(());
    supervisor.shutdown().await;
    info!("stopped; downloads resume on next start");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! { () = ctrl_c => {}, () = term => {} }
}

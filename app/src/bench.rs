//! `seedsync benchmark`: downloads items from the seedbox with lftp and with
//! SeedSync's own SFTP downloader at several settings, times them, and checks
//! that every copy is byte-for-byte the same as the first.
//!
//! It uses the saved settings and the seedbox key SeedSync already pinned,
//! so it works next to a running SeedSync (for example with `docker exec`).

use crate::own_folder::{Known, OwnFolder};
use crate::probe::{cpu_time, open_connections};
use seedsync_core::{ScannedFile, Settings, TransferEngine};
use seedsync_remote::local_scan::LFTP_TEMP_SUFFIX;
use seedsync_remote::remote_scan::LFTP_STATUS_SUFFIX;
use seedsync_remote::ssh::shell_quote;
use seedsync_store::Store;
use seedsync_supervisor::{
    BackendFactory, HOST_KEY, HOST_PUBLIC_KEY, LftpBackend, PinnedHostKey, RemoteLister,
};
use seedsync_transfer::{
    AnyEngine, Engine, Transfer, TransferError, TransferErrorKind, TransferJob,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub const HELP: &str = "\
Usage:
  seedsync benchmark <NAME>... [--runs <N>] [--parallel <LIST>]
                     [--connections <LIST>] [--limit <N>]
                     [--engines <LIST>] [--max-gb <N>] [--dir <DIR>]
                     [--config-dir <DIR>]

Downloads every <NAME> (a file or folder in the seedbox folder from Settings)
as a queue, with lftp and with SeedSync's own downloader, once per run for
each combination of settings. It prints the time, the total speed, the CPU
time and the most SSH connections seen for every run, then the median of each
combination and the fastest one. Every copy is checked against the first one
and deleted. At the end the first copies are checked against checksums made
on the seedbox (if it has sha256sum or shasum).

With several names and no --parallel or --connections, a short test runs: one
at a time and up to 4 at once, with 4 and 16 connections per file, 2 runs.

Two speeds are shown. \"On disk\" counts until every file is really written to
the disk and is the one to compare: lftp ends while part of a file is still in
memory, SeedSync's own downloader does not. \"Transfer\" stops when the engine
says it is done. Each run starts after the disk has caught up.

  --runs <N>            runs of each combination (default 3, or 2 for
                        the short test)
  --parallel <LIST>     how many of the names download at the same time, e.g.
                        1,2,4 (default 1); needs at least that many names
  --connections <LIST>  connections per file to try, e.g. 4,8,16 (default:
                        the saved settings). It is used for single files and
                        for files inside folders
  --limit <N>           total connections allowed, shared by the downloads
                        running at once (default: the saved connection
                        limit, or 32 if there is none). Seedboxes often
                        refuse or ban too many connections, so raise it in
                        steps
  --engines <LIST>      lftp, native or lftp,native (default both)
  --max-gb <N>          refuse to start if the files of the whole test add
                        up to more than this many GB (default 50). SSH
                        itself and retries after a dropped connection come
                        on top
  --dir <DIR>           where the copies go while the test runs (default:
                        the system temp folder); it needs room for one copy
                        of all the names

Connections are counted 4 times a second, so a very short peak can be missed.
Stop other downloads first, or they share the speed. The first run can be
slower while the seedbox reads from its own disk, which the median smooths
out. Ctrl+C stops the test and deletes its files. Your download folder and
SeedSync's history are not touched.";

/// The error when the test is cancelled.
const STOPPED: &str = "stopped before the test was done";
/// Size and SHA-256 (hex) by path inside an item.
type Sums = BTreeMap<String, (u64, String)>;
/// The total connection limit when the settings have none.
const SAFE_LIMIT: u32 = 32;
/// Room left free on the disk on top of the copies.
const SPARE_BYTES: u64 = 1_000_000_000;

#[derive(Debug)]
struct Options {
    names: Vec<String>,
    runs: u32,
    dir: PathBuf,
    config_dir: Option<PathBuf>,
    connections: Vec<u32>,
    parallel: Vec<u32>,
    engines: Vec<Which>,
    limit: Option<u32>,
    max_gb: u32,
}

/// A number from 1 to `max`.
fn number(arg: &str, value: &str, max: u32) -> Result<u32, String> {
    value
        .trim()
        .parse()
        .ok()
        .filter(|n| (1..=max).contains(n))
        .ok_or_else(|| format!("{arg}: '{value}' must be a number from 1 to {max}"))
}

/// A comma-separated list of numbers from 1 to `max`, without repeats.
fn numbers(arg: &str, value: &str, max: u32) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let n = number(arg, part, max)?;
        if !out.contains(&n) {
            out.push(n);
        }
    }
    if out.is_empty() {
        return Err(format!("{arg} needs at least one number"));
    }
    Ok(out)
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut names: Vec<String> = Vec::new();
    let mut runs = None;
    let mut dir = std::env::temp_dir();
    let mut config_dir = None;
    let mut connections = Vec::new();
    let mut parallel = Vec::new();
    let mut engines = vec![Which::Lftp, Which::Native];
    let mut limit = None;
    let mut max_gb = 50;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--runs" => {
                runs = Some(number(arg, value()?, 100)?);
            }
            "--dir" => dir = value()?.into(),
            "--config-dir" => config_dir = Some(value()?.into()),
            "--connections" => connections = numbers(arg, value()?, 64)?,
            "--parallel" => parallel = numbers(arg, value()?, 16)?,
            "--limit" => limit = Some(number(arg, value()?, 256)?),
            "--max-gb" => max_gb = number(arg, value()?, 100_000)?,
            "--engines" => {
                engines = Vec::new();
                for word in value()?.split(',').map(str::trim) {
                    let which = match word {
                        "lftp" => Which::Lftp,
                        "native" => Which::Native,
                        other => {
                            return Err(format!("--engines: '{other}' is not lftp or native"));
                        }
                    };
                    if !engines.contains(&which) {
                        engines.push(which);
                    }
                }
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown option {other} (try --help)"));
            }
            other => {
                if !names.iter().any(|n| n == other) {
                    names.push(other.to_owned());
                }
            }
        }
    }
    if names.is_empty() {
        return Err("give the name of a file or folder on the seedbox to download".into());
    }
    let short = names.len() > 1 && parallel.is_empty() && connections.is_empty();
    if short {
        connections = vec![4, 16];
        parallel = vec![1, names.len().min(4) as u32];
    } else if parallel.is_empty() {
        parallel = vec![1];
    }
    if let Some(p) = parallel.iter().find(|p| **p as usize > names.len()) {
        return Err(format!(
            "--parallel {p} needs at least {p} names to download at once (got {})",
            names.len()
        ));
    }
    Ok(Options {
        names,
        runs: runs.unwrap_or(if short { 2 } else { 3 }),
        dir,
        config_dir,
        connections,
        parallel,
        engines,
        limit,
        max_gb,
    })
}

pub fn main(args: &[String]) -> Result<(), String> {
    let opts = parse(args)?;
    let config_dir = match &opts.config_dir {
        Some(dir) => dir.clone(),
        None => crate::run::config_dir(&[])?,
    };
    if !crate::owner::db_exists(&config_dir) {
        return Err(format!(
            "SeedSync has not been set up in {} yet. Start SeedSync and fill in the settings first",
            config_dir.display()
        ));
    }
    let loaded = Store::open_read_only(&config_dir).and_then(|store| {
        let (settings, _) = store.load_settings()?;
        let pinned = PinnedHostKey {
            fingerprint: store.value(HOST_KEY)?,
            public_key: store.value(HOST_PUBLIC_KEY)?,
        };
        Ok((settings, pinned))
    });
    let (settings, pinned) = loaded.map_err(|e| e.to_string())?;
    let missing = settings.missing_required();
    if !missing.is_empty() {
        return Err(
            "the seedbox settings are not filled in yet; finish them in the web UI first".into(),
        );
    }
    if pinned.fingerprint.is_none() {
        return Err("SeedSync has not connected to the seedbox yet, so its key is not known. Start SeedSync once and let it scan, then run this again".into());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("could not start: {e}"))?;
    runtime.block_on(run(opts, settings, pinned))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Lftp,
    Native,
}

impl Which {
    fn label(self) -> &'static str {
        match self {
            Self::Lftp => "lftp",
            Self::Native => "native",
        }
    }
}

/// One setting combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Combo {
    /// Connections per file; `None` keeps the saved settings.
    connections: Option<u32>,
    parallel: u32,
    which: Which,
}

impl Combo {
    fn describe(&self) -> String {
        let connections = self
            .connections
            .map_or_else(|| "saved".to_owned(), |c| c.to_string());
        format!(
            "{:<7} {:>2} at once  {connections:>5} per file",
            self.which.label(),
            self.parallel
        )
    }
}

/// What every run has in common.
struct Bench {
    settings: Settings,
    factory: LftpBackend,
    pinned: PinnedHostKey,
    items: Vec<ScannedFile>,
    /// Total connections allowed.
    limit: u32,
    /// Turns true when the test should stop.
    stop: watch::Receiver<bool>,
}

/// A combination that worked, with the time of each of its runs.
struct Sample {
    combo: Combo,
    /// Until the engine said it was done.
    transfer: Duration,
    /// Until every file was on the disk.
    on_disk: Duration,
    /// Most SSH connections that were open.
    peak: usize,
}

/// Every run's outcome.
#[derive(Default)]
struct Results {
    samples: Vec<Sample>,
    /// Combinations that failed. They are not tried again.
    failed: Vec<(Combo, String)>,
    /// The copies match checksums made on the seedbox. False when it has no
    /// tool for that.
    seedbox_checked: bool,
}

async fn run(
    opts: Options,
    mut settings: Settings,
    mut pinned: PinnedHostKey,
) -> Result<(), String> {
    // lftp's ssh needs the seedbox key in a file. SeedSync's own file is
    // left alone; this private copy is deleted at the end.
    let state = tempfile::Builder::new()
        .prefix("seedsync-benchmark-")
        .tempdir()
        .map_err(|e| format!("could not create a temporary folder: {e}"))?;
    let factory = LftpBackend {
        known_hosts: state.path().join("known_hosts"),
    };

    // Find the items, which also proves the login and the pinned key work.
    let mut lister = factory.build(&settings, &pinned).lister;
    let scan = lister
        .scan()
        .await
        .map_err(|e| format!("could not list the seedbox folder: {e}"))?;
    // The scan just checked the key against the pinned fingerprint.
    if pinned.public_key.is_none() {
        pinned.public_key = RemoteLister::host_public_key(&mut lister);
    }
    let items = find_items(&opts.names, &scan.files, &settings.lftp.remote_path)?;
    if !scan.complete && items.iter().any(|i| i.is_dir) {
        return Err("the seedbox could not list everything in its folder (some of it can't be read), so a folder can't be checked. Use single files".into());
    }
    refuse_links(&mut lister, &items, &settings.lftp.remote_path).await?;
    RemoteLister::disconnect(&mut lister).await;

    let l = &mut settings.lftp;
    let saved_limit = l.num_max_total_connections;
    let limit = opts.limit.unwrap_or(match saved_limit {
        0 => SAFE_LIMIT,
        n => n,
    });
    if let Some(p) = opts.parallel.iter().find(|p| **p > limit) {
        return Err(format!(
            "{p} downloads at once don't fit in a limit of {limit} connections; raise --limit"
        ));
    }
    println!("{} {}", seedsync_core::APP_NAME, seedsync_core::VERSION);
    if opts.engines.contains(&Which::Lftp) {
        let version = seedsync_transfer::lftp_version(Path::new("lftp"))
            .await
            .map_err(|e| e.to_string())?;
        println!("lftp {version}");
    }
    println!(
        "Saved settings: {} downloads at once, {} connections per single file, {} per file in a folder, {} files of a folder at once, connection limit {}",
        l.num_max_parallel_downloads,
        l.num_max_connections_per_root_file,
        l.num_max_connections_per_dir_file,
        l.num_max_parallel_files_per_download,
        match saved_limit {
            0 => "none".to_owned(),
            n => n.to_string(),
        }
    );
    println!(
        "This test: at most {limit} connections in all, shared by the downloads running at once"
    );

    let total: u64 = items.iter().map(|i| i.size).sum();
    let (stop_tx, stop) = watch::channel(false);
    let bench = Bench {
        settings,
        factory,
        pinned,
        items,
        limit,
        stop,
    };
    let (combos, same) = combinations(&bench, &opts);
    for (c, first) in &same {
        println!(
            "Skipped: {} comes to the same connections as {} under this limit",
            c.describe(),
            first.describe()
        );
    }
    let passes = combos.len() as u64 * u64::from(opts.runs);
    let traffic = total.saturating_mul(passes);
    println!(
        "Each run downloads {} item(s), {:.1} MB. {passes} runs, {:.1} GB of files in all",
        bench.items.len(),
        total as f64 / 1e6,
        traffic as f64 / 1e9
    );
    if traffic > u64::from(opts.max_gb) * 1_000_000_000 {
        return Err(format!(
            "that is more than {} GB. Use smaller files, fewer --runs, --parallel or --connections values or one engine, or allow it with --max-gb",
            opts.max_gb
        ));
    }

    let no_folder = |e| format!("could not create a folder in {}: {e}", opts.dir.display());
    let made_dir = make_dir(&opts.dir).map_err(no_folder)?;
    // Always a new folder with a random name, so what is deleted at the end
    // is only ever what this test made.
    let folder = match OwnFolder::create_random(&opts.dir, "seedsync-benchmark-") {
        Ok(folder) => folder,
        Err(e) => {
            if let Some(dir) = made_dir {
                let _ = dir.delete_if_empty();
            }
            return Err(no_folder(e));
        }
    };
    tokio::spawn(async move {
        interrupted().await;
        println!("Stopping and cleaning up...");
        stop_tx.send_replace(true);
        // Kept, so waiting for a stop goes on working.
        std::future::pending::<()>().await;
    });
    let result = timed_runs(&bench, &folder, &combos, opts.runs).await;
    // Every run has deleted its own folder. Anything else in here isn't
    // from this test, or couldn't be deleted, and stays.
    let cleaned = folder.delete_if_empty().map_err(|e| {
        format!(
            "could not delete the test folder {}: {e}. Please look at what is in it",
            folder.path().display()
        )
    });
    if let Some(dir) = made_dir {
        // Only when empty, so nothing else is ever deleted.
        let _ = dir.delete_if_empty();
    }
    let result = result.and_then(|r| report(&r, &combos, total));
    match (result, cleaned) {
        (Err(a), Err(b)) => Err(format!("{a}\nerror: {b}")),
        (Err(e), _) | (_, Err(e)) => Err(e),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Makes `dir` if it isn't there yet. Gives it back only if it was made
/// here.
fn make_dir(dir: &Path) -> std::io::Result<Option<OwnFolder>> {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Ok(None);
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    std::fs::create_dir_all(parent)?;
    // As `mkdir` does; the umask takes away what it should.
    let mode = rustix::fs::Mode::from_raw_mode(0o777);
    match OwnFolder::create(parent, name, mode) {
        Ok(made) => Ok(Some(made)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(e),
    }
}

/// Ctrl+C, or being asked to end (`docker stop`).
async fn interrupted() {
    use tokio::signal::unix::{SignalKind, signal};
    let term = async {
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => if r.is_err() { std::future::pending().await },
        () = term => {}
    }
}

fn find_items(
    names: &[String],
    files: &[ScannedFile],
    remote_path: &str,
) -> Result<Vec<ScannedFile>, String> {
    names
        .iter()
        .map(|name| match files.iter().find(|f| &f.name == name) {
            Some(f) if f.size == 0 => Err(format!("{name} is empty, so there is nothing to time")),
            Some(f) => Ok(f.clone()),
            None => {
                let some: Vec<_> = files.iter().take(20).map(|f| f.name.as_str()).collect();
                Err(format!(
                    "{name} is not in {remote_path} on the seedbox. Some of what is there: {}",
                    some.join(", ")
                ))
            }
        })
        .collect()
}

/// Refuses folders with links in them: lftp copies a link as a link and the
/// native engine skips it, so the two would not do the same work.
async fn refuse_links(
    lister: &mut <LftpBackend as BackendFactory>::Lister,
    items: &[ScannedFile],
    remote_path: &str,
) -> Result<(), String> {
    let root = remote_path.trim_end_matches('/');
    for item in items.iter().filter(|i| i.is_dir) {
        let folder = format!("{root}/{}/", item.name);
        let out = lister
            .client()
            .exec(
                &format!("find {} -type l", shell_quote(&folder)),
                Duration::from_secs(60),
            )
            .await
            .map_err(|e| format!("could not look inside {}: {e}", item.name))?;
        if !out.success() {
            return Err(format!(
                "could not look for links in {}: {}",
                item.name,
                out.stderr_text()
            ));
        }
        if !out.stdout.is_empty() {
            return Err(format!(
                "{} has links in it, which the two engines treat differently. Pick another folder or single files",
                item.name
            ));
        }
    }
    Ok(())
}

/// Every combination to time, and those left out because the connection
/// limit makes them the same as an earlier one (given with it).
fn combinations(bench: &Bench, opts: &Options) -> (Vec<Combo>, Vec<(Combo, Combo)>) {
    let connections: Vec<Option<u32>> = if opts.connections.is_empty() {
        vec![None]
    } else {
        opts.connections.iter().copied().map(Some).collect()
    };
    /// What the limit leaves of each job: files at once and connections per
    /// file for lftp, and the most connections one file gets.
    type Shape = Vec<(u32, u32, u32)>;
    let mut seen: Vec<(Combo, Shape)> = Vec::new();
    let mut same = Vec::new();
    for &parallel in &opts.parallel {
        for &connections in &connections {
            for &which in &opts.engines {
                let combo = Combo {
                    connections,
                    parallel,
                    which,
                };
                let shape: Shape = bench
                    .jobs(combo)
                    .iter()
                    .map(|j| {
                        let (files, per_file) = j.connection_split();
                        (
                            files,
                            per_file,
                            j.connections_per_file.min(j.connection_limit),
                        )
                    })
                    .collect();
                match seen
                    .iter()
                    .find(|(c, s)| c.which == which && c.parallel == parallel && *s == shape)
                {
                    Some((first, _)) => same.push((combo, *first)),
                    None => seen.push((combo, shape)),
                }
            }
        }
    }
    (seen.into_iter().map(|(c, _)| c).collect(), same)
}

impl Bench {
    fn check_stop(&self) -> Result<(), String> {
        if *self.stop.borrow() {
            Err(STOPPED.into())
        } else {
            Ok(())
        }
    }

    /// The saved settings, changed to this combination.
    fn settings_for(&self, combo: Combo) -> Settings {
        let mut s = self.settings.clone();
        s.lftp.transfer_engine = match combo.which {
            Which::Lftp => TransferEngine::Lftp,
            Which::Native => TransferEngine::Native,
        };
        if let Some(n) = combo.connections.and_then(NonZeroU32::new) {
            s.lftp.num_max_connections_per_root_file = n;
            s.lftp.num_max_connections_per_dir_file = n;
        }
        s
    }

    /// One job per item, set up as SeedSync's queue does.
    fn jobs(&self, combo: Combo) -> Vec<TransferJob> {
        let s = self.settings_for(combo);
        self.items
            .iter()
            .map(|item| {
                let mut job =
                    TransferJob::from_settings(&s, &item.name, item.is_dir, Some(item.size));
                // The queue shares the total limit between its download
                // slots.
                job.connection_limit = (self.limit / combo.parallel).max(1);
                job
            })
            .collect()
    }
}

async fn timed_runs(
    bench: &Bench,
    folder: &OwnFolder,
    combos: &[Combo],
    runs: u32,
) -> Result<Results, String> {
    let total: u64 = bench.items.iter().map(|i| i.size).sum();
    if let Ok(free) = seedsync_transfer::progress::free_bytes(&folder.inside())
        && free < total.saturating_add(SPARE_BYTES)
    {
        return Err(format!(
            "not enough room in {}: {:.1} GB free, needs {:.1} GB. Pick another --dir or smaller files",
            folder.path().display(),
            free as f64 / 1e9,
            total.saturating_add(SPARE_BYTES) as f64 / 1e9
        ));
    }
    // The first copy of each item is what every later copy must match.
    let mut reference: BTreeMap<String, Sums> = BTreeMap::new();
    let known = made_by_test(&bench.items);
    let mut count = 0u32;
    let mut results = Results::default();
    for run in 1..=runs {
        // Swap the order each run so no setting always gets the seedbox's
        // warm cache.
        let mut order = combos.to_vec();
        if run % 2 == 0 {
            order.reverse();
        }
        for combo in order {
            if results.failed.iter().any(|(c, _)| *c == combo) {
                continue;
            }
            bench.check_stop()?;
            // A new folder every time: nothing left from one run can reach
            // the next.
            count += 1;
            let name = format!("run-{count}");
            let dir = folder
                .check()
                .and_then(|()| {
                    OwnFolder::create(folder.path(), name.as_ref(), rustix::fs::Mode::RWXU)
                })
                .map_err(|e| {
                    format!(
                        "could not create a folder in {}: {e}",
                        folder.path().display()
                    )
                })?;
            let ended = one_run(bench, combo, &dir).await;
            let checked = match &ended {
                Ok((sample, cpu)) => {
                    println!(
                        "run {run}  {}  {:>7.1} s  {:>7.1} MB/s on disk  {:>7.1} MB/s transfer  cpu {:>6.1} s  {:>3} connections seen",
                        combo.describe(),
                        sample.on_disk.as_secs_f64(),
                        mb_per_s(total, sample.on_disk),
                        mb_per_s(total, sample.transfer),
                        cpu.as_secs_f64(),
                        sample.peak
                    );
                    check_copies(bench, combo, &dir, &mut reference).await
                }
                // The next setting may well work, for example after the
                // seedbox refused this many connections.
                Err(e) if e.kind == TransferErrorKind::Temporary => {
                    println!("run {run}  {}  failed: {e}", combo.describe());
                    Ok(())
                }
                Err(e) if e.kind == TransferErrorKind::Stopped => Err(STOPPED.into()),
                Err(e) => Err(format!("{} failed: {e}", combo.which.label())),
            };
            // Whatever happened, the copies go. Copies that pile up would
            // fill the disk, so failing to delete them ends the test.
            let deleted = dir
                .delete(&known)
                .await
                .map_err(|e| format!("could not delete {}: {e}", dir.path().display()));
            match (checked, deleted) {
                (Err(a), Err(b)) => return Err(format!("{a}\nerror: {b}")),
                (Err(e), _) | (_, Err(e)) => return Err(e),
                (Ok(()), Ok(())) => {}
            }
            match ended {
                Ok((sample, _)) => results.samples.push(sample),
                Err(e) => results.failed.push((combo, e.to_string())),
            }
        }
    }
    bench.check_stop()?;
    if !reference.is_empty() {
        println!("\nChecking against the seedbox's own checksums...");
        let mut stop = bench.stop.clone();
        // Done last, so the seedbox reading the files doesn't speed up the
        // first run.
        results.seedbox_checked = tokio::select! {
            r = check_with_seedbox(bench, &reference) => r?,
            _ = stop.wait_for(|s| *s) => return Err(STOPPED.into()),
        };
    }
    Ok(results)
}

/// Downloads every item once and times it. Gives the CPU time used too.
async fn one_run(
    bench: &Bench,
    combo: Combo,
    dir: &OwnFolder,
) -> Result<(Sample, Duration), TransferError> {
    let settings = bench.settings_for(combo);
    let engine = bench.factory.build(&settings, &bench.pinned).engine;
    let mut jobs = bench.jobs(combo);
    for job in &mut jobs {
        job.local_dir = dir.path().to_owned();
    }

    // Anything still waiting to be written would share the disk with this
    // run.
    let flush = dir.inside();
    tokio::task::spawn_blocking(move || {
        rustix::fs::syncfs(std::fs::File::open(flush)?).map_err(std::io::Error::from)
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)))
    .map_err(|e| TransferError {
        kind: TransferErrorKind::LocalPermission,
        message: format!("could not write waiting data to disk before the run: {e}"),
    })?;

    let port = settings.lftp.remote_port.get();
    let mut peak = 0;
    let cpu_before = cpu_time();
    let start = Instant::now();
    {
        // Ends the downloads on Ctrl+C, or when they would no longer write
        // into this test's own folder.
        let (halt, halted) = watch::channel(false);
        let mut stop = bench.stop.clone();
        let mut in_place = dir.check();
        halt.send_replace(in_place.is_err());
        // Asked right before every download starts.
        let may_start = {
            let (check, halted, stop) = (dir.checker(), halted.clone(), stop.clone());
            let folder = dir.path().display().to_string();
            move || {
                if *halted.borrow() || *stop.borrow() {
                    return Err(TransferError {
                        kind: TransferErrorKind::Stopped,
                        message: STOPPED.into(),
                    });
                }
                check().map_err(|e| TransferError {
                    kind: TransferErrorKind::LocalPermission,
                    message: format!("{folder}: {e}"),
                })
            }
        };
        let downloads = download_all(&engine, &jobs, combo.parallel as usize, halted, may_start);
        tokio::pin!(downloads);
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let result = loop {
            let halting = *halt.borrow();
            tokio::select! {
                r = &mut downloads => break r,
                _ = stop.wait_for(|s| *s), if !halting => {
                    halt.send_replace(true);
                }
                _ = tick.tick() => {
                    if in_place.is_ok() {
                        in_place = dir.check();
                        if in_place.is_err() {
                            halt.send_replace(true);
                        }
                    }
                    let open = tokio::task::spawn_blocking(move || open_connections(port)).await;
                    peak = peak.max(open.unwrap_or(0));
                }
            }
        };
        in_place
            .and_then(|()| dir.check())
            .map_err(|e| TransferError {
                kind: TransferErrorKind::LocalPermission,
                message: format!("{}: {e}", dir.path().display()),
            })?;
        result?;
    }
    let transfer = start.elapsed();
    let copies = dir.inside();
    tokio::task::spawn_blocking(move || flush_tree(&copies))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        .map_err(|e| TransferError {
            kind: TransferErrorKind::LocalPermission,
            message: format!("could not write the copies to disk: {e}"),
        })?;
    let sample = Sample {
        combo,
        transfer,
        on_disk: start.elapsed(),
        peak,
    };
    Ok((sample, cpu_time().saturating_sub(cpu_before)))
}

/// Every file and folder a run makes: the copies, and the names both
/// engines use while they work. A name missing here is not deleted, and the
/// test says so.
fn made_by_test(items: &[ScannedFile]) -> Known {
    fn add(items: &[ScannedFile], parent: &Path, known: &mut Known) {
        for item in items {
            if item.is_dir {
                let path = parent.join(&item.name);
                add(&item.children, &path, known);
                known.folders.insert(path);
                continue;
            }
            for name in [
                item.name.clone(),
                format!("{}{LFTP_TEMP_SUFFIX}", item.name),
            ] {
                let status = format!("{name}{LFTP_STATUS_SUFFIX}");
                // The native engine's note of which seedbox file this is.
                let source = format!(".seedsync-source-{status}");
                // Both are written under another name first.
                for made in [
                    format!(".seedsync-tmp-{status}"),
                    format!("{source}.tmp"),
                    status,
                    source,
                ] {
                    known.files.insert(parent.join(made));
                }
                known.files.insert(parent.join(name));
            }
        }
    }
    let mut known = Known::default();
    add(items, Path::new(""), &mut known);
    // The lftp engine's claim on each item, and the claim being rewritten.
    let claims = Path::new(seedsync_core::JOBS_DIR);
    for item in items {
        known.files.insert(claims.join(&item.name));
        let tmp = format!("{}{}", item.name, seedsync_transfer::partial::STAMP_TMP);
        known.files.insert(claims.join(tmp));
    }
    known.folders.insert(claims.to_owned());
    known
}

/// Waits until every file under `path` is on the disk. Gives how many files
/// that were.
fn flush_tree(path: &Path) -> std::io::Result<usize> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() {
        let mut files = 0;
        for entry in std::fs::read_dir(path)? {
            files += flush_tree(&entry?.path())?;
        }
        Ok(files)
    } else if meta.is_file() {
        std::fs::File::open(path)?.sync_all()?;
        Ok(1)
    } else {
        Ok(0)
    }
}

/// Checks every downloaded copy: the files and sizes the scan listed, and
/// the same content as the first copy of that item.
async fn check_copies(
    bench: &Bench,
    combo: Combo,
    dir: &OwnFolder,
    reference: &mut BTreeMap<String, Sums>,
) -> Result<(), String> {
    for item in &bench.items {
        let copy = dir.inside().join(&item.name);
        let stop = bench.stop.clone();
        let sums = tokio::task::spawn_blocking(move || tree_sums(&copy, &stop))
            .await
            .map_err(|e| e.to_string())??;
        if let Some(what) = difference(item, &sums) {
            return Err(format!(
                "{}: {}: {what}. Either it changed on the seedbox during the test, or the download is wrong; if it didn't change, please report this",
                combo.describe(),
                item.name
            ));
        }
        let first = reference
            .entry(item.name.clone())
            .or_insert_with(|| sums.clone());
        if *first != sums {
            return Err(format!(
                "{}: {} differs from the first copy. Nothing was changed in your download folder. If the file didn't change on the seedbox during the test, please report this",
                combo.describe(),
                item.name
            ));
        }
    }
    Ok(())
}

/// What is wrong with a copy compared with the seedbox scan, if anything:
/// a missing, extra or wrongly sized file.
fn difference(item: &ScannedFile, sums: &Sums) -> Option<String> {
    fn add(item: &ScannedFile, path: &str, out: &mut BTreeMap<String, u64>) {
        if item.is_dir {
            for c in &item.children {
                let sub = if path.is_empty() {
                    c.name.clone()
                } else {
                    format!("{path}/{}", c.name)
                };
                add(c, &sub, out);
            }
        } else {
            out.insert(path.to_owned(), item.size);
        }
    }
    let mut want = BTreeMap::new();
    add(item, "", &mut want);
    for (path, size) in &want {
        match sums.get(path) {
            None => return Some(format!("'{path}' is missing")),
            Some((have, _)) if have != size => {
                return Some(format!("'{path}' has {have} bytes instead of {size}"));
            }
            Some(_) => {}
        }
    }
    sums.keys()
        .find(|p| !want.contains_key(*p))
        .map(|p| format!("'{p}' is not in the seedbox listing"))
}

/// Compares the first copies with checksums made on the seedbox. False if
/// it has no tool to make them.
async fn check_with_seedbox(
    bench: &Bench,
    reference: &BTreeMap<String, Sums>,
) -> Result<bool, String> {
    const NO_TOOL: u32 = 97;
    let mut lister = bench.factory.build(&bench.settings, &bench.pinned).lister;
    let root = bench.settings.lftp.remote_path.trim_end_matches('/');
    for (name, sums) in reference {
        for (rel, (size, sum)) in sums {
            let path = if rel.is_empty() {
                format!("{root}/{name}")
            } else {
                format!("{root}/{name}/{rel}")
            };
            // Reading through a redirect keeps odd names out of the output.
            let command = format!(
                "f={}; if command -v sha256sum >/dev/null 2>&1; then sha256sum < \"$f\"; \
                 elif command -v shasum >/dev/null 2>&1; then shasum -a 256 < \"$f\"; \
                 else exit {NO_TOOL}; fi",
                shell_quote(&path)
            );
            // Allows for a slow, busy disk: 5 MB/s.
            let timeout = Duration::from_secs(60 + size / 5_000_000);
            let out = lister
                .client()
                .exec(&command, timeout)
                .await
                .map_err(|e| format!("could not make checksums on the seedbox: {e}"))?;
            if out.exit_status == Some(NO_TOOL) {
                RemoteLister::disconnect(&mut lister).await;
                return Ok(false);
            }
            let text = String::from_utf8_lossy(&out.stdout);
            let theirs = text.split_whitespace().next().unwrap_or("");
            if !out.success() || theirs.len() != 64 {
                return Err(format!(
                    "could not make a checksum of {path} on the seedbox: {}",
                    out.stderr_text()
                ));
            }
            if !theirs.eq_ignore_ascii_case(sum) {
                return Err(format!(
                    "the downloads of {path} differ from the file on the seedbox. Nothing was changed in your download folder; if the file didn't change during the test, please report this"
                ));
            }
        }
    }
    RemoteLister::disconnect(&mut lister).await;
    Ok(true)
}

/// Downloads every job, `at_once` at a time, like the queue does. When one
/// fails, or `stop` turns true, the others are stopped. Returns only when
/// every download has ended. `may_start` is asked right before each one
/// starts; if it says no, that is a failure like any other.
async fn download_all(
    engine: &AnyEngine,
    jobs: &[TransferJob],
    at_once: usize,
    mut stop: watch::Receiver<bool>,
    may_start: impl Fn() -> Result<(), TransferError> + Clone + Send + 'static,
) -> Result<(), TransferError> {
    let (halt_tx, halt) = watch::channel(false);
    let mut pending = jobs.iter().cloned();
    let mut running = tokio::task::JoinSet::new();
    let mut result = Ok(());
    loop {
        while result.is_ok() && running.len() < at_once.max(1) {
            let Some(job) = pending.next() else { break };
            let (engine, halt, may_start) = (engine.clone(), halt.clone(), may_start.clone());
            running.spawn(async move {
                if *halt.borrow() {
                    return Err(TransferError {
                        kind: TransferErrorKind::Stopped,
                        message: STOPPED.into(),
                    });
                }
                may_start()?;
                download(&engine, &job, halt).await
            });
        }
        let halted = *halt_tx.borrow();
        let ended = tokio::select! {
            ended = running.join_next() => ended,
            _ = stop.wait_for(|s| *s), if !halted => {
                if result.is_ok() {
                    result = Err(TransferError {
                        kind: TransferErrorKind::Stopped,
                        message: STOPPED.into(),
                    });
                }
                halt_tx.send_replace(true);
                continue;
            }
        };
        let error = match ended {
            None => return result,
            Some(Ok(Ok(()))) => continue,
            Some(Ok(Err(e))) => e,
            Some(Err(e)) => TransferError {
                kind: TransferErrorKind::Temporary,
                message: format!("a download task ended unexpectedly: {e}"),
            },
        };
        if result.is_ok() {
            result = Err(error);
        }
        halt_tx.send_replace(true);
    }
}

/// One download, stopped properly when `halt` turns true.
async fn download(
    engine: &AnyEngine,
    job: &TransferJob,
    mut halt: watch::Receiver<bool>,
) -> Result<(), TransferError> {
    let transfer = engine.start(job).await?;
    let handle = transfer.stop_handle();
    let done = transfer.wait();
    tokio::pin!(done);
    let ended = tokio::select! {
        r = &mut done => Some(r),
        _ = halt.wait_for(|h| *h) => None,
    };
    if let Some(r) = ended {
        return r;
    }
    handle.stop();
    done.await
}

/// The middle value, or the mean of the middle two.
fn median(sorted: &[Duration]) -> Option<Duration> {
    let mid = sorted.len() / 2;
    let high = *sorted.get(mid)?;
    if sorted.len() % 2 == 1 {
        return Some(high);
    }
    let low = *sorted.get(mid.checked_sub(1)?)?;
    Some((low + high) / 2)
}

/// Prints the median of every combination and which was fastest.
fn report(results: &Results, combos: &[Combo], total: u64) -> Result<(), String> {
    println!("\nMedian speed of all downloads together, until on disk (slowest to fastest run):");
    let mut speeds: Vec<(Combo, f64)> = Vec::new();
    for combo in combos {
        if let Some((_, why)) = results.failed.iter().find(|(c, _)| c == combo) {
            println!("{}  failed: {why}", combo.describe());
            continue;
        }
        let mine = results.samples.iter().filter(|s| s.combo == *combo);
        let peak = mine.clone().map(|s| s.peak).max().unwrap_or(0);
        let mut transfers: Vec<Duration> = mine.clone().map(|s| s.transfer).collect();
        transfers.sort_unstable();
        let mut times: Vec<Duration> = mine.map(|s| s.on_disk).collect();
        times.sort_unstable();
        let (Some(mid), Some(fast), Some(slow)) = (median(&times), times.first(), times.last())
        else {
            continue;
        };
        let speed = mb_per_s(total, mid);
        println!(
            "{}  {speed:>7.1} MB/s  ({:.1} to {:.1})  transfer {:>7.1} MB/s  {peak:>3} connections seen",
            combo.describe(),
            mb_per_s(total, *slow),
            mb_per_s(total, *fast),
            mb_per_s(total, median(&transfers).unwrap_or(mid))
        );
        speeds.push((*combo, speed));
    }
    speeds.sort_by(|a, b| b.1.total_cmp(&a.1));
    if let Some((best, speed)) = speeds.first() {
        println!("\nFastest: {}  {speed:.1} MB/s", best.describe());
        for (c, s) in speeds.iter().skip(1).filter(|(_, s)| *s >= speed * 0.9) {
            println!("Close (within 10%): {}  {s:.1} MB/s", c.describe());
        }
        println!(
            "{}",
            if results.seedbox_checked {
                "Every download matched the seedbox's checksums."
            } else {
                "Every download matched the first copy byte for byte. The seedbox has no sha256sum or shasum, so the first copy itself could only be checked for missing files and sizes."
            }
        );
    }
    match results.failed.len() {
        0 => Ok(()),
        n => Err(format!("{n} combination(s) failed, see above")),
    }
}

fn mb_per_s(bytes: u64, took: Duration) -> f64 {
    bytes as f64 / 1e6 / took.as_secs_f64().max(1e-9)
}

/// Size and SHA-256 of every file under `path`, or of `path` itself (then
/// the name is empty), by relative name. Links are left out, as the seedbox
/// scan leaves them out: lftp copies them and the native engine doesn't.
/// Gives up when `stop` turns true.
fn tree_sums(path: &Path, stop: &watch::Receiver<bool>) -> Result<Sums, String> {
    let mut out = Sums::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let full = if rel.as_os_str().is_empty() {
            path.to_owned()
        } else {
            path.join(&rel)
        };
        let err = |e: std::io::Error| format!("could not read {}: {e}", full.display());
        let meta = std::fs::symlink_metadata(&full).map_err(err)?;
        if meta.is_dir() {
            for entry in std::fs::read_dir(&full).map_err(err)? {
                stack.push(rel.join(entry.map_err(err)?.file_name()));
            }
        } else if meta.is_file() {
            out.insert(
                rel.to_string_lossy().into_owned(),
                file_sum(&full, stop).map_err(err)?.ok_or(STOPPED)?,
            );
        }
    }
    Ok(out)
}

/// `None` when stopped half way.
fn file_sum(path: &Path, stop: &watch::Receiver<bool>) -> std::io::Result<Option<(u64, String)>> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0;
    loop {
        if *stop.borrow() {
            return Ok(None);
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    let hex = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(Some((size, hex)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn options_are_read() {
        let o = parse(&args(&["Movie", "--runs", "5", "--dir", "/data/tmp"])).unwrap();
        assert_eq!(o.names, ["Movie"]);
        assert_eq!(o.runs, 5);
        assert_eq!(o.dir, PathBuf::from("/data/tmp"));
        assert!(o.config_dir.is_none());
        assert!(o.connections.is_empty());
        assert_eq!(o.parallel, [1]);
        assert_eq!(o.engines, [Which::Lftp, Which::Native]);
        assert_eq!(parse(&args(&["x"])).unwrap().runs, 3);

        let o = parse(&args(&[
            "a",
            "b",
            "a",
            "--connections",
            "4, 8,16,8",
            "--parallel",
            "1,2",
            "--engines",
            "native",
        ]))
        .unwrap();
        assert_eq!(o.names, ["a", "b"]);
        assert_eq!(o.connections, [4, 8, 16]);
        assert_eq!(o.parallel, [1, 2]);
        assert_eq!(o.engines, [Which::Native]);
    }

    #[test]
    fn bad_options_are_explained() {
        assert!(parse(&args(&[])).is_err());
        assert!(parse(&args(&["a", "--runs", "0"])).is_err());
        assert!(parse(&args(&["a", "--runs"])).is_err());
        assert!(parse(&args(&["a", "--fast"])).is_err());
        assert!(parse(&args(&["a", "--connections", "0"])).is_err());
        assert!(parse(&args(&["a", "--connections", "65"])).is_err());
        assert!(parse(&args(&["a", "--connections", ","])).is_err());
        assert!(parse(&args(&["a", "--engines", "ftp"])).is_err());
        // Two at once needs two names.
        assert!(parse(&args(&["a", "--parallel", "2"])).is_err());
        assert!(parse(&args(&["a", "b", "--parallel", "2"])).is_ok());
    }

    #[test]
    fn limits_are_read() {
        let o = parse(&args(&["a", "--limit", "64", "--max-gb", "250"])).unwrap();
        assert_eq!((o.limit, o.max_gb), (Some(64), 250));
        let o = parse(&args(&["a"])).unwrap();
        assert_eq!((o.limit, o.max_gb), (None, 50));
        assert!(parse(&args(&["a", "--limit", "0"])).is_err());
        assert!(parse(&args(&["a", "--limit", "1000"])).is_err());
    }

    #[test]
    fn several_names_alone_give_the_short_test() {
        let o = parse(&args(&["a", "b", "c", "d", "e"])).unwrap();
        assert_eq!(o.parallel, [1, 4]);
        assert_eq!(o.connections, [4, 16]);
        assert_eq!(o.runs, 2);
        let o = parse(&args(&["a", "b", "--runs", "5"])).unwrap();
        assert_eq!((o.parallel, o.runs), (vec![1, 2], 5));
        let o = parse(&args(&["a", "b", "--connections", "8"])).unwrap();
        assert_eq!((o.parallel, o.runs), (vec![1], 3));
    }

    #[test]
    fn missing_extra_and_short_files_are_found() {
        let file = |name: &str, size| ScannedFile::file(name, size, None);
        let subs = ScannedFile::dir("Subs", None, vec![file("en", 4)]);
        let item = ScannedFile::dir("Show", None, vec![file("e1", 3), subs]);
        let sums = |list: &[(&str, u64)]| -> Sums {
            list.iter()
                .map(|(n, s)| ((*n).to_owned(), (*s, String::new())))
                .collect()
        };
        assert_eq!(difference(&item, &sums(&[("e1", 3), ("Subs/en", 4)])), None);
        for bad in [
            &[("e1", 3)][..],
            &[("e1", 3), ("Subs/en", 5)],
            &[("e1", 3), ("Subs/en", 4), ("new", 1)],
        ] {
            assert!(difference(&item, &sums(bad)).is_some(), "{bad:?}");
        }
        assert_eq!(difference(&file("film", 9), &sums(&[("", 9)])), None);
    }

    #[test]
    fn median_of_odd_and_even_counts() {
        let s = |list: &[u64]| -> Vec<Duration> {
            list.iter().map(|n| Duration::from_secs(*n)).collect()
        };
        assert_eq!(median(&s(&[])), None);
        assert_eq!(median(&s(&[4])), Some(Duration::from_secs(4)));
        assert_eq!(median(&s(&[2, 4])), Some(Duration::from_secs(3)));
        assert_eq!(median(&s(&[1, 5, 90])), Some(Duration::from_secs(5)));
    }

    fn bench(limit: u32) -> Bench {
        let item = |name: &str, is_dir| ScannedFile {
            name: name.into(),
            is_dir,
            size: 100,
            modified: None,
            children: Vec::new(),
        };
        Bench {
            settings: Settings::default(),
            factory: LftpBackend {
                known_hosts: PathBuf::from("/nowhere"),
            },
            pinned: PinnedHostKey::default(),
            items: vec![item("film.mkv", false), item("Show S01", true)],
            limit,
            stop: watch::channel(false).1,
        }
    }

    #[test]
    fn the_limit_is_shared_by_downloads_at_once() {
        let jobs = bench(32).jobs(Combo {
            connections: Some(16),
            parallel: 2,
            which: Which::Lftp,
        });
        assert_eq!(jobs[0].connection_split(), (1, 16));
        assert_eq!(jobs[1].connection_split(), (1, 16));
        assert!(jobs.iter().all(|j| j.connection_limit == 16));
    }

    #[test]
    fn combinations_the_limit_makes_equal_run_once() {
        let opts = parse(&args(&[
            "film.mkv",
            "Show S01",
            "--parallel",
            "1,2",
            "--connections",
            "8,16",
            "--engines",
            "lftp",
        ]))
        .unwrap();
        // 16 in all is 8 each for two downloads, so asking for 16 per file
        // changes nothing there.
        let (combos, same) = combinations(&bench(16), &opts);
        let brief: Vec<_> = combos.iter().map(|c| (c.parallel, c.connections)).collect();
        assert_eq!(brief, [(1, Some(8)), (1, Some(16)), (2, Some(8))]);
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].0.connections, Some(16));
        assert_eq!(same[0].1.connections, Some(8));
        assert_eq!(combinations(&bench(64), &opts).0.len(), 4);
    }

    #[test]
    fn a_new_dir_is_only_ours_if_made_here() {
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("a/b");
        let made = make_dir(&dir).unwrap().unwrap();
        assert!(dir.is_dir());
        assert!(make_dir(&dir).unwrap().is_none());
        assert!(make_dir(Path::new("/")).unwrap().is_none());
        made.delete_if_empty().unwrap();
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn no_download_starts_after_a_failed_check() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        let bench = bench(64);
        let combo = Combo {
            connections: None,
            parallel: 1,
            which: Which::Lftp,
        };
        let engine = bench.factory.build(&bench.settings, &bench.pinned).engine;
        let asked = Arc::new(AtomicU32::new(0));
        let count = asked.clone();
        let (_stop, stopped) = watch::channel(false);
        let jobs = [bench.jobs(combo), bench.jobs(combo)].concat();
        let ended = download_all(&engine, &jobs, 1, stopped, move || {
            count.fetch_add(1, Ordering::Relaxed);
            Err(TransferError {
                kind: TransferErrorKind::LocalPermission,
                message: "moved".into(),
            })
        })
        .await;
        // The engine would have failed in another way had it been started.
        assert_eq!(ended.unwrap_err().message, "moved");
        assert_eq!(asked.load(Ordering::Relaxed), 1);
    }

    /// Every file and folder under `root`, relative to it.
    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut todo = vec![PathBuf::new()];
        while let Some(rel) = todo.pop() {
            for entry in std::fs::read_dir(root.join(&rel)).unwrap() {
                let entry = entry.unwrap();
                let path = rel.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    todo.push(path.clone());
                }
                out.push(path);
            }
        }
        out
    }

    #[test]
    fn the_names_a_run_makes_are_known() {
        let known = made_by_test(&[ScannedFile::dir(
            "Show",
            None,
            vec![ScannedFile::file("a.mkv", 1, None)],
        )]);
        for name in [
            "Show/a.mkv",
            "Show/a.mkv.lftp",
            "Show/a.mkv.lftp-pget-status",
            "Show/a.mkv.lftp.lftp-pget-status",
            "Show/.seedsync-source-a.mkv.lftp.lftp-pget-status",
            "Show/.seedsync-source-a.mkv.lftp-pget-status.tmp",
            "Show/.seedsync-tmp-a.mkv.lftp-pget-status",
        ] {
            assert!(known.files.contains(Path::new(name)), "{name}");
        }
        assert!(!known.files.contains(Path::new("a.mkv")));
        // The engine's claim on the item, as it writes it.
        let claims = tempfile::tempdir().unwrap();
        seedsync_transfer::partial::claim(claims.path(), "Show").unwrap();
        for entry in walk(claims.path()) {
            assert!(
                known.files.contains(&entry) || known.folders.contains(&entry),
                "{}",
                entry.display()
            );
        }
        assert_eq!(known.folders.len(), 2);
    }

    #[test]
    fn copies_are_flushed_through_the_open_folder() {
        let parent = tempfile::tempdir().unwrap();
        let dir = OwnFolder::create_random(parent.path(), "run-").unwrap();
        std::fs::create_dir(dir.path().join("Show")).unwrap();
        std::fs::write(dir.path().join("Show/a"), b"x").unwrap();
        std::fs::write(dir.path().join("b"), b"x").unwrap();
        // The two copies and the folder's marker.
        assert_eq!(flush_tree(&dir.inside()).unwrap(), 3);
    }

    #[test]
    fn hashing_stops_when_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"x").unwrap();
        let stop = watch::channel(true).1;
        assert_eq!(tree_sums(dir.path(), &stop).unwrap_err(), STOPPED);
    }

    #[test]
    fn tree_sums_spot_a_difference() {
        let go = watch::channel(false).1;
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for d in [a.path(), b.path()] {
            std::fs::create_dir_all(d.join("x/sub")).unwrap();
            std::fs::write(d.join("x/sub/one"), b"same").unwrap();
            std::fs::write(d.join("x/two"), b"also same").unwrap();
        }
        assert_eq!(
            tree_sums(&a.path().join("x"), &go).unwrap(),
            tree_sums(&b.path().join("x"), &go).unwrap()
        );
        std::fs::write(b.path().join("x/two"), b"also samE").unwrap();
        assert_ne!(
            tree_sums(&a.path().join("x"), &go).unwrap(),
            tree_sums(&b.path().join("x"), &go).unwrap()
        );
        std::fs::write(b.path().join("x/two"), b"also same").unwrap();
        std::fs::write(b.path().join("x/extra"), b"").unwrap();
        assert_ne!(
            tree_sums(&a.path().join("x"), &go).unwrap(),
            tree_sums(&b.path().join("x"), &go).unwrap()
        );
    }
}

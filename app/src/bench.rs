//! `seedsync benchmark`: downloads items from the seedbox with lftp and with
//! SeedSync's own SFTP downloader at several settings, times them, and checks
//! that every copy is byte-for-byte the same as the first.
//!
//! It uses the saved settings and the seedbox key SeedSync already pinned,
//! so it works next to a running SeedSync (for example with `docker exec`).

use crate::probe::{cpu_time, open_connections};
use seedsync_core::{ScannedFile, Settings, TransferEngine};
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

pub const HELP: &str = "\
Usage:
  seedsync benchmark <NAME>... [--runs <N>] [--parallel <LIST>]
                     [--connections <LIST>] [--limit <N>]
                     [--engines <LIST>] [--max-gb <N>] [--dir <DIR>]
                     [--config-dir <DIR>]

Downloads every <NAME> (a file or folder in the seedbox folder from Settings)
as a queue, with lftp and with SeedSync's own downloader, once per run for
each combination of settings. It prints the time, the total speed, the CPU
time and the most SSH connections open for every run, then the median of each
combination and the fastest one. Every copy is checked to be identical to the
first one and then deleted.

Two speeds are shown. \"On disk\" counts until every file is really written to
the disk and is the one to compare: lftp ends while part of a file is still in
memory, SeedSync's own downloader does not. \"Transfer\" stops when the engine
says it is done. Each run starts after the disk has caught up.

  --runs <N>            runs of each combination (default 3)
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
  --max-gb <N>          refuse to start if the whole test would download
                        more than this many GB (default 100)
  --dir <DIR>           where the copies go while the test runs (default:
                        the system temp folder); it needs room for one copy
                        of all the names

Stop other downloads first, or they share the speed. The first run can be
slower while the seedbox reads from its own disk, which the median smooths
out. Ctrl+C stops the test and deletes its files. Your download folder and
SeedSync's history are not touched.";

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
    let mut runs = 3;
    let mut dir = std::env::temp_dir();
    let mut config_dir = None;
    let mut connections = Vec::new();
    let mut parallel = vec![1];
    let mut engines = vec![Which::Lftp, Which::Native];
    let mut limit = None;
    let mut max_gb = 100;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--runs" => {
                runs = value()?
                    .parse()
                    .ok()
                    .filter(|n| (1..=100).contains(n))
                    .ok_or("--runs must be a number from 1 to 100")?;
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
    if let Some(p) = parallel.iter().find(|p| **p as usize > names.len()) {
        return Err(format!(
            "--parallel {p} needs at least {p} names to download at once (got {})",
            names.len()
        ));
    }
    Ok(Options {
        names,
        runs,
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
    let loaded = Store::open(&config_dir).and_then(|(store, _)| {
        let (settings, _) = store.load_settings()?;
        let pinned = PinnedHostKey {
            fingerprint: store.value(HOST_KEY)?,
            public_key: store.value(HOST_PUBLIC_KEY)?,
        };
        Ok((settings, pinned))
    });
    crate::owner::match_config_owner(&config_dir);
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
    runtime.block_on(run(opts, config_dir, settings, pinned))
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
    /// Where the copies go.
    root: PathBuf,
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
}

async fn run(
    opts: Options,
    config_dir: PathBuf,
    mut settings: Settings,
    mut pinned: PinnedHostKey,
) -> Result<(), String> {
    let factory = LftpBackend {
        known_hosts: config_dir.join("known_hosts"),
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
    RemoteLister::disconnect(&mut lister).await;
    let items = find_items(&opts.names, &scan.files, &settings.lftp.remote_path)?;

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
    let bench = Bench {
        settings,
        factory,
        pinned,
        items,
        limit,
        root: opts
            .dir
            .join(format!("seedsync-benchmark-{}", std::process::id())),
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
        "Each run downloads {} item(s), {:.1} MB. {passes} runs, {:.1} GB of traffic in all",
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

    let made_dir = !opts.dir.exists();
    std::fs::create_dir_all(&bench.root)
        .map_err(|e| format!("could not create {}: {e}", bench.root.display()))?;
    let result = tokio::select! {
        r = timed_runs(&bench, &combos, opts.runs) => r,
        () = interrupted() => {
            println!("Stopping and cleaning up...");
            Err("stopped before the test was done".to_owned())
        }
    };
    clean_up(&bench.root).await;
    if made_dir {
        // Only removed when empty, so nothing else is ever deleted.
        let _ = std::fs::remove_dir(&opts.dir);
    }
    report(&result?, &combos, total)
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

/// Deletes the test's own folder. A download that was just cut off can
/// still be writing its last block, so it is tried a few times.
async fn clean_up(root: &Path) {
    for _ in 0..20 {
        let _ = std::fs::remove_dir_all(root);
        if !root.exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !root.exists() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("Could not delete {}, please delete it", root.display());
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

async fn timed_runs(bench: &Bench, combos: &[Combo], runs: u32) -> Result<Results, String> {
    let total: u64 = bench.items.iter().map(|i| i.size).sum();
    if let Ok(free) = seedsync_transfer::progress::free_bytes(&bench.root)
        && free < total.saturating_add(SPARE_BYTES)
    {
        return Err(format!(
            "not enough room in {}: {:.1} GB free, needs {:.1} GB. Pick another --dir or smaller files",
            bench.root.display(),
            free as f64 / 1e9,
            total.saturating_add(SPARE_BYTES) as f64 / 1e9
        ));
    }
    // The first copy of each item is what every later copy must match.
    let mut reference: BTreeMap<String, BTreeMap<PathBuf, [u8; 32]>> = BTreeMap::new();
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
            let dir = bench.root.join("copy");
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
            match one_run(bench, combo, &dir).await {
                Ok((sample, cpu)) => {
                    println!(
                        "run {run}  {}  {:>7.1} s  {:>7.1} MB/s on disk  {:>7.1} MB/s transfer  cpu {:>6.1} s  {:>3} connections open",
                        combo.describe(),
                        sample.on_disk.as_secs_f64(),
                        mb_per_s(total, sample.on_disk),
                        mb_per_s(total, sample.transfer),
                        cpu.as_secs_f64(),
                        sample.peak
                    );
                    check_copies(bench, combo, &dir, &mut reference).await?;
                    results.samples.push(sample);
                }
                // The next setting may well work, for example after the
                // seedbox refused this many connections.
                Err(e) if e.kind == TransferErrorKind::Temporary => {
                    println!("run {run}  {}  failed: {e}", combo.describe());
                    results.failed.push((combo, e.to_string()));
                }
                Err(e) => return Err(format!("{} failed: {e}", combo.which.label())),
            }
            clean_up(&dir).await;
        }
    }
    Ok(results)
}

/// Downloads every item once and times it. Gives the CPU time used too.
async fn one_run(
    bench: &Bench,
    combo: Combo,
    dir: &Path,
) -> Result<(Sample, Duration), TransferError> {
    let settings = bench.settings_for(combo);
    let engine = bench.factory.build(&settings, &bench.pinned).engine;
    let mut jobs = bench.jobs(combo);
    for job in &mut jobs {
        job.local_dir = dir.to_owned();
    }

    // Anything still waiting to be written would share the disk with this
    // run.
    let flush = dir.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        rustix::fs::syncfs(std::fs::File::open(flush)?).map_err(std::io::Error::from)
    })
    .await;

    let port = settings.lftp.remote_port.get();
    let mut peak = 0;
    let cpu_before = cpu_time();
    let start = Instant::now();
    {
        let downloads = download_all(&engine, &jobs, combo.parallel as usize);
        tokio::pin!(downloads);
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                r = &mut downloads => break r?,
                _ = tick.tick() => {
                    let open = tokio::task::spawn_blocking(move || open_connections(port)).await;
                    peak = peak.max(open.unwrap_or(0));
                }
            }
        }
    }
    let transfer = start.elapsed();
    let copies = dir.to_owned();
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

/// Waits until every file under `path` is on the disk.
fn flush_tree(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() {
        for entry in std::fs::read_dir(path)? {
            flush_tree(&entry?.path())?;
        }
        Ok(())
    } else {
        std::fs::File::open(path)?.sync_all()
    }
}

/// Compares every downloaded copy with the first one of that item.
async fn check_copies(
    bench: &Bench,
    combo: Combo,
    dir: &Path,
    reference: &mut BTreeMap<String, BTreeMap<PathBuf, [u8; 32]>>,
) -> Result<(), String> {
    for item in &bench.items {
        let copy = dir.join(&item.name);
        let sums = tokio::task::spawn_blocking(move || tree_hash(&copy))
            .await
            .map_err(|e| e.to_string())??;
        if *reference
            .entry(item.name.clone())
            .or_insert_with(|| sums.clone())
            != sums
        {
            return Err(format!(
                "{}: {} differs from the first copy. Nothing was changed in your download folder; please report this",
                combo.describe(),
                item.name
            ));
        }
    }
    Ok(())
}

/// Downloads every job, `at_once` at a time, like the queue does. When one
/// fails the others are stopped.
async fn download_all(
    engine: &AnyEngine,
    jobs: &[TransferJob],
    at_once: usize,
) -> Result<(), TransferError> {
    let mut pending = jobs.iter().cloned();
    let mut running = tokio::task::JoinSet::new();
    let result = loop {
        while running.len() < at_once.max(1) {
            let Some(job) = pending.next() else { break };
            let engine = engine.clone();
            running.spawn(async move { engine.start(&job).await?.wait().await });
        }
        match running.join_next().await {
            None => break Ok(()),
            Some(Ok(Ok(()))) => {}
            Some(Ok(Err(e))) => break Err(e),
            Some(Err(e)) => {
                break Err(TransferError {
                    kind: TransferErrorKind::Temporary,
                    message: format!("a download task ended unexpectedly: {e}"),
                });
            }
        }
    };
    running.shutdown().await;
    result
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
            "{}  {speed:>7.1} MB/s  ({:.1} to {:.1})  transfer {:>7.1} MB/s  {peak:>3} connections open",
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
        println!("Every download matched the first copy byte for byte.");
    }
    match results.failed.len() {
        0 => Ok(()),
        n => Err(format!("{n} combination(s) failed, see above")),
    }
}

fn mb_per_s(bytes: u64, took: Duration) -> f64 {
    bytes as f64 / 1e6 / took.as_secs_f64().max(1e-9)
}

/// SHA-256 of every file under `path` (or of `path` itself), by relative name.
fn tree_hash(path: &Path) -> Result<BTreeMap<PathBuf, [u8; 32]>, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let full = if rel.as_os_str().is_empty() {
            path.to_owned()
        } else {
            path.join(&rel)
        };
        let meta = std::fs::symlink_metadata(&full)
            .map_err(|e| format!("could not read {}: {e}", full.display()))?;
        if meta.is_dir() {
            let entries = std::fs::read_dir(&full)
                .map_err(|e| format!("could not read {}: {e}", full.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("could not read {}: {e}", full.display()))?;
                stack.push(rel.join(entry.file_name()));
            }
        } else {
            out.insert(rel, file_hash(&full)?);
        }
    }
    Ok(out)
}

fn file_hash(path: &Path) -> Result<[u8; 32], String> {
    let err = |e: std::io::Error| format!("could not read {}: {e}", path.display());
    let mut file = std::fs::File::open(path).map_err(err)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).map_err(err)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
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
        assert_eq!((o.limit, o.max_gb), (None, 100));
        assert!(parse(&args(&["a", "--limit", "0"])).is_err());
        assert!(parse(&args(&["a", "--limit", "1000"])).is_err());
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
            root: PathBuf::from("/nowhere"),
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
    fn tree_hash_spots_a_difference() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for d in [a.path(), b.path()] {
            std::fs::create_dir_all(d.join("x/sub")).unwrap();
            std::fs::write(d.join("x/sub/one"), b"same").unwrap();
            std::fs::write(d.join("x/two"), b"also same").unwrap();
        }
        assert_eq!(
            tree_hash(&a.path().join("x")).unwrap(),
            tree_hash(&b.path().join("x")).unwrap()
        );
        std::fs::write(b.path().join("x/two"), b"also samE").unwrap();
        assert_ne!(
            tree_hash(&a.path().join("x")).unwrap(),
            tree_hash(&b.path().join("x")).unwrap()
        );
        std::fs::write(b.path().join("x/two"), b"also same").unwrap();
        std::fs::write(b.path().join("x/extra"), b"").unwrap();
        assert_ne!(
            tree_hash(&a.path().join("x")).unwrap(),
            tree_hash(&b.path().join("x")).unwrap()
        );
    }
}

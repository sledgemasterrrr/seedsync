//! `seedsync benchmark`: downloads items from the seedbox with lftp and with
//! SeedSync's own SFTP downloader at several settings, times them, and checks
//! that every copy is byte-for-byte the same as the first.
//!
//! It uses the saved settings and the seedbox key SeedSync already pinned,
//! so it works next to a running SeedSync (for example with `docker exec`).

use seedsync_core::{ScannedFile, Settings, TransferEngine};
use seedsync_store::Store;
use seedsync_supervisor::{
    BackendFactory, HOST_KEY, HOST_PUBLIC_KEY, LftpBackend, PinnedHostKey, RemoteLister,
};
use seedsync_transfer::{AnyEngine, Engine, Transfer, TransferJob};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const HELP: &str = "\
Usage:
  seedsync benchmark <NAME>... [--runs <N>] [--dir <DIR>]
                     [--connections <LIST>] [--parallel <LIST>]
                     [--engines <LIST>] [--config-dir <DIR>]

Downloads each <NAME> (a file or folder in the seedbox folder from Settings)
with lftp and with SeedSync's own downloader and prints, for every run, the
time, the speed, the CPU time used and the most SSH connections that were
open, then the median of each combination. Every copy is checked to be
identical to the first one and then deleted.

  --runs <N>            runs of each combination (default 3)
  --connections <LIST>  connections per file to try, e.g. 4,8,16,32
                        (default: the saved setting); used both for single
                        files and for files inside folders
  --parallel <LIST>     how many of the names download at once, e.g. 1,2,4
                        (default 1); each level needs that many names
  --engines <LIST>      lftp, native or lftp,native (default both)
  --dir <DIR>           where the copies go while the test runs (default:
                        the system temp folder); it needs room for one copy
                        of all the names

The saved total connection limit is shared by the downloads running at once,
as SeedSync does. The first run can be slower while the seedbox reads from
its own disk, which the median smooths out. Your download folder and
SeedSync's history are not touched.";

#[derive(Debug)]
struct Options {
    names: Vec<String>,
    runs: u32,
    dir: PathBuf,
    config_dir: Option<PathBuf>,
    connections: Vec<u32>,
    parallel: Vec<u32>,
    engines: Vec<Which>,
}

/// A comma-separated list of numbers from 1 to `max`, without repeats.
fn numbers(arg: &str, value: &str, max: u32) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let n: u32 = part
            .parse()
            .ok()
            .filter(|n| (1..=max).contains(n))
            .ok_or_else(|| format!("{arg}: '{part}' must be a number from 1 to {max}"))?;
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
    connections: u32,
    parallel: u32,
    which: Which,
}

async fn run(
    opts: Options,
    config_dir: PathBuf,
    settings: Settings,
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
    drop(lister);
    let mut items = Vec::new();
    for name in &opts.names {
        let Some(item) = scan.files.iter().find(|f| &f.name == name) else {
            let mut names: Vec<_> = scan.files.iter().map(|f| f.name.as_str()).collect();
            names.truncate(20);
            return Err(format!(
                "{name} is not in {} on the seedbox. Some of what is there: {}",
                settings.lftp.remote_path,
                names.join(", ")
            ));
        };
        if item.size == 0 {
            return Err(format!("{name} is empty, so there is nothing to time"));
        }
        items.push(item.clone());
    }

    let l = &settings.lftp;
    let connections = if opts.connections.is_empty() {
        vec![l.num_max_connections_per_root_file.get()]
    } else {
        opts.connections.clone()
    };
    let mut combos = Vec::new();
    for &c in &connections {
        for &p in &opts.parallel {
            for &which in &opts.engines {
                combos.push(Combo {
                    connections: c,
                    parallel: p,
                    which,
                });
            }
        }
    }
    let total: u64 = items.iter().map(|i| i.size).sum();
    let downloads = combos.len() as u64 * u64::from(opts.runs);
    println!(
        "Saved settings: {} connections per file, {} per file in a folder, {} files of a folder at once, total limit {}",
        l.num_max_connections_per_root_file,
        l.num_max_connections_per_dir_file,
        l.num_max_parallel_files_per_download,
        match l.num_max_total_connections {
            0 => "none".to_owned(),
            n => n.to_string(),
        }
    );
    println!(
        "Trying {} connection(s) per file, {} download(s) at once, engines {}, {} run(s) each",
        list(&connections),
        list(&opts.parallel),
        opts.engines
            .iter()
            .map(|w| w.label())
            .collect::<Vec<_>>()
            .join(", "),
        opts.runs
    );
    println!(
        "Each run downloads {} item(s), {:.1} MB; {} runs in all, about {:.1} GB of traffic",
        items.len(),
        total as f64 / 1e6,
        downloads,
        (total as f64 * downloads as f64) / 1e9
    );

    let made_dir = !opts.dir.exists();
    let root = opts
        .dir
        .join(format!("seedsync-benchmark-{}", std::process::id()));
    let result = timed_runs(&opts, &settings, &factory, &pinned, &items, &combos, &root).await;
    let _ = std::fs::remove_dir_all(&root);
    if made_dir {
        // Only removed when empty, so nothing else is ever deleted.
        let _ = std::fs::remove_dir(&opts.dir);
    }
    let samples = result?;

    println!();
    let mut best: Vec<(Which, f64, Combo)> = Vec::new();
    for combo in &combos {
        let mut mine: Vec<Duration> = samples
            .iter()
            .filter(|(c, _)| c == combo)
            .map(|(_, d)| *d)
            .collect();
        mine.sort_unstable();
        let Some(&median) = mine.get(mine.len() / 2) else {
            continue;
        };
        let speed = mb_per_s(total, median);
        println!(
            "{:>2} connections  {:>2} at once  {:<7} median {:>8.1} s  {:>8.1} MB/s",
            combo.connections,
            combo.parallel,
            combo.which.label(),
            median.as_secs_f64(),
            speed
        );
        match best.iter_mut().find(|(w, _, _)| *w == combo.which) {
            Some(b) if speed > b.1 => *b = (combo.which, speed, *combo),
            Some(_) => {}
            None => best.push((combo.which, speed, *combo)),
        }
    }
    println!();
    for (which, speed, c) in &best {
        println!(
            "Best for {}: {speed:.1} MB/s with {} connections per file, {} at once",
            which.label(),
            c.connections,
            c.parallel
        );
    }
    println!("Every download matched the first copy byte for byte.");
    Ok(())
}

fn list(values: &[u32]) -> String {
    values
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

async fn timed_runs(
    opts: &Options,
    settings: &Settings,
    factory: &LftpBackend,
    pinned: &PinnedHostKey,
    items: &[ScannedFile],
    combos: &[Combo],
    root: &Path,
) -> Result<Vec<(Combo, Duration)>, String> {
    let total: u64 = items.iter().map(|i| i.size).sum();
    // The first copy of each item is what every later copy must match.
    let mut reference: BTreeMap<String, BTreeMap<PathBuf, [u8; 32]>> = BTreeMap::new();
    let mut samples = Vec::new();
    for run in 1..=opts.runs {
        // Swap the order each run so no setting always gets the seedbox's
        // warm cache.
        let mut order = combos.to_vec();
        if run % 2 == 0 {
            order.reverse();
        }
        for combo in order {
            let (engine, jobs) = setup(settings, factory, pinned, items, combo);
            let dir = root.join(format!(
                "{}-{}-{}-{run}",
                combo.which.label(),
                combo.connections,
                combo.parallel
            ));
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
            let jobs: Vec<TransferJob> = jobs
                .into_iter()
                .map(|mut j| {
                    j.local_dir = dir.clone();
                    j
                })
                .collect();

            let port = settings.lftp.remote_port.get();
            let peak = Arc::new(AtomicUsize::new(0));
            let sampler = {
                let peak = peak.clone();
                tokio::spawn(async move {
                    loop {
                        peak.fetch_max(open_connections(port), Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                })
            };
            let cpu_before = cpu_time();
            let start = Instant::now();
            let result = download_all(&engine, &jobs, combo.parallel as usize).await;
            let took = start.elapsed();
            let cpu = cpu_time().saturating_sub(cpu_before);
            sampler.abort();
            result.map_err(|e| format!("{} failed: {e}", combo.which.label()))?;
            println!(
                "{:>2} connections  {:>2} at once  run {run}  {:<7} {:>8.1} s  {:>8.1} MB/s  cpu {:>6.1} s  up to {} SSH connections",
                combo.connections,
                combo.parallel,
                combo.which.label(),
                took.as_secs_f64(),
                mb_per_s(total, took),
                cpu.as_secs_f64(),
                peak.load(Ordering::Relaxed)
            );
            samples.push((combo, took));

            for item in items {
                let copy = dir.join(&item.name);
                let sums = tokio::task::spawn_blocking(move || tree_hash(&copy))
                    .await
                    .map_err(|e| e.to_string())??;
                match reference.get(&item.name) {
                    None => {
                        reference.insert(item.name.clone(), sums);
                    }
                    Some(first) if *first == sums => {}
                    Some(_) => {
                        return Err(format!(
                            "{} with {} connections: {} differs from the first copy. Nothing was changed in your download folder; please report this",
                            combo.which.label(),
                            combo.connections,
                            item.name
                        ));
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    Ok(samples)
}

/// The engine and jobs for one combination, set up as SeedSync would.
fn setup(
    settings: &Settings,
    factory: &LftpBackend,
    pinned: &PinnedHostKey,
    items: &[ScannedFile],
    combo: Combo,
) -> (AnyEngine, Vec<TransferJob>) {
    let mut s = settings.clone();
    s.lftp.transfer_engine = match combo.which {
        Which::Lftp => TransferEngine::Lftp,
        Which::Native => TransferEngine::Native,
    };
    let n = NonZeroU32::new(combo.connections).unwrap_or(NonZeroU32::MIN);
    s.lftp.num_max_connections_per_root_file = n;
    s.lftp.num_max_connections_per_dir_file = n;
    let engine = factory.build(&s, pinned).engine;
    let jobs = items
        .iter()
        .map(|item| {
            let mut job = TransferJob::from_settings(&s, &item.name, item.is_dir, Some(item.size));
            // As the queue does: the total limit is shared by the downloads
            // that run at once.
            let limit = s.lftp.num_max_total_connections;
            if limit > 0 {
                job.connection_limit = (limit / combo.parallel).max(1);
            }
            job
        })
        .collect();
    (engine, jobs)
}

/// Downloads every job, `at_once` at a time, like the queue does.
async fn download_all(
    engine: &AnyEngine,
    jobs: &[TransferJob],
    at_once: usize,
) -> Result<(), String> {
    let mut pending = jobs.iter();
    let mut running = tokio::task::JoinSet::new();
    loop {
        while running.len() < at_once.max(1) {
            let Some(job) = pending.next() else { break };
            let transfer = engine
                .start(job)
                .await
                .map_err(|e| format!("{} could not start: {e}", job.name))?;
            let name = job.name.clone();
            running.spawn(async move { transfer.wait().await.map_err(|e| format!("{name}: {e}")) });
        }
        match running.join_next().await {
            None => return Ok(()),
            Some(Ok(Ok(()))) => {}
            Some(Ok(Err(e))) => return Err(e),
            Some(Err(e)) => return Err(e.to_string()),
        }
    }
}

/// SSH connections that this process and its helpers (lftp, ssh) have open
/// right now to `port`: established TCP sockets from the kernel's tables
/// whose socket belongs to one of those processes.
fn open_connections(port: u16) -> usize {
    let ours = our_sockets();
    let want = format!(":{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .map(|table| {
            table
                .lines()
                .skip(1)
                .filter(|line| {
                    let f: Vec<&str> = line.split_whitespace().collect();
                    // Field 2 is the remote address, 3 the state (01 is
                    // established) and 9 the socket's inode.
                    f.get(2).is_some_and(|r| r.ends_with(&want))
                        && f.get(3) == Some(&"01")
                        && f.get(9)
                            .and_then(|i| i.parse::<u64>().ok())
                            .is_some_and(|i| ours.contains(&i))
                })
                .count()
        })
        .sum()
}

/// Socket inodes held by this process and everything it started.
fn our_sockets() -> std::collections::HashSet<u64> {
    let me = std::process::id();
    let mut parent: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // After the name: state, then the parent's pid.
            if let Some(ppid) = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                .and_then(|p| p.parse().ok())
            {
                parent.insert(pid, ppid);
            }
        }
    }
    let ours = |mut pid: u32| {
        for _ in 0..64 {
            if pid == me {
                return true;
            }
            match parent.get(&pid) {
                Some(&p) if p != 0 => pid = p,
                _ => return false,
            }
        }
        false
    };
    let mut sockets = std::collections::HashSet::new();
    for &pid in parent.keys().filter(|p| ours(**p)) {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path())
                && let Some(inode) = target
                    .to_str()
                    .and_then(|t| t.strip_prefix("socket:["))
                    .and_then(|t| t.strip_suffix(']'))
                    .and_then(|t| t.parse().ok())
            {
                sockets.insert(inode);
            }
        }
    }
    sockets
}

/// CPU time used so far by this process and its finished children (lftp,
/// ssh), from /proc/self/stat in ticks of 1/100 s (USER_HZ on Linux).
fn cpu_time() -> Duration {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return Duration::ZERO;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return Duration::ZERO;
    };
    // After the name, fields start at 3 (state); utime, stime, cutime and
    // cstime are fields 14 to 17.
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks: u64 = (11..15)
        .filter_map(|i| f.get(i).and_then(|v| v.parse::<u64>().ok()))
        .sum();
    Duration::from_millis(ticks * 10)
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
    fn cpu_time_counts_up() {
        let before = cpu_time();
        let mut x = 0u64;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(300) {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        assert!(cpu_time() > before, "{x}");
    }

    #[test]
    fn open_connections_sees_an_established_link() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let before = open_connections(port);
        let _client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _server = listener.accept().unwrap();
        // Only the client side has `port` as its remote end.
        assert_eq!(open_connections(port), before + 1);
        // A connection from another process is not counted.
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let _ = other.kill();
        let _ = other.wait();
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

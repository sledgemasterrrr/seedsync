//! `seedsync benchmark`: downloads one item from the seedbox with lftp and
//! with SeedSync's own SFTP downloader, times both, and checks that the two
//! copies are byte-for-byte the same.
//!
//! It uses the saved settings and the seedbox key SeedSync already pinned,
//! so it works next to a running SeedSync (for example with `docker exec`).

use seedsync_core::{Settings, TransferEngine};
use seedsync_store::Store;
use seedsync_supervisor::{
    BackendFactory, HOST_KEY, HOST_PUBLIC_KEY, LftpBackend, PinnedHostKey, RemoteLister,
};
use seedsync_transfer::{Engine, Transfer, TransferJob};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const HELP: &str = "\
Usage:
  seedsync benchmark <NAME> [--runs <N>] [--dir <DIR>] [--config-dir <DIR>]

Downloads <NAME> (a file or folder in the seedbox folder from Settings) with
lftp and with SeedSync's own downloader, <N> times each (default 3), and
prints the time and speed of every run and the median of each engine (the
first run can be slower while the seedbox reads from its own disk, which the
median smooths out). The copies are checked to be
identical and then deleted. <DIR> is where they go while the test runs
(default: the system temp folder); it needs room for two copies.
Your download folder and SeedSync's history are not touched.";

struct Options {
    name: String,
    runs: u32,
    dir: PathBuf,
    config_dir: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut name = None;
    let mut runs = 3;
    let mut dir = std::env::temp_dir();
    let mut config_dir = None;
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
            other if other.starts_with("--") => {
                return Err(format!("unknown option {other} (try --help)"));
            }
            other if name.is_none() => name = Some(other.to_owned()),
            other => return Err(format!("only one name can be given, got {other} too")),
        }
    }
    Ok(Options {
        name: name.ok_or("give the name of a file or folder on the seedbox to download")?,
        runs,
        dir,
        config_dir,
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

async fn run(
    opts: Options,
    config_dir: PathBuf,
    settings: Settings,
    mut pinned: PinnedHostKey,
) -> Result<(), String> {
    let factory = LftpBackend {
        known_hosts: config_dir.join("known_hosts"),
    };
    let build = |which: Which, pinned: &PinnedHostKey| {
        let mut s = settings.clone();
        s.lftp.transfer_engine = match which {
            Which::Lftp => TransferEngine::Lftp,
            Which::Native => TransferEngine::Native,
        };
        factory.build(&s, pinned)
    };

    // Find the item, which also proves the login and the pinned key work.
    let mut lister = build(Which::Lftp, &pinned).lister;
    let scan = lister
        .scan()
        .await
        .map_err(|e| format!("could not list the seedbox folder: {e}"))?;
    // The scan just checked the key against the pinned fingerprint.
    if pinned.public_key.is_none() {
        pinned.public_key = RemoteLister::host_public_key(&mut lister);
    }
    let Some(item) = scan.files.iter().find(|f| f.name == opts.name) else {
        let mut names: Vec<_> = scan.files.iter().map(|f| f.name.as_str()).collect();
        names.truncate(20);
        return Err(format!(
            "{} is not in {} on the seedbox. Some of what is there: {}",
            opts.name,
            settings.lftp.remote_path,
            names.join(", ")
        ));
    };
    if item.size == 0 {
        return Err(format!(
            "{} is empty, so there is nothing to time",
            item.name
        ));
    }
    let job = TransferJob::from_settings(&settings, &item.name, item.is_dir, Some(item.size));
    let engines = [
        (Which::Lftp, build(Which::Lftp, &pinned).engine),
        (Which::Native, build(Which::Native, &pinned).engine),
    ];

    let made_dir = !opts.dir.exists();
    let root = opts
        .dir
        .join(format!("seedsync-benchmark-{}", std::process::id()));
    let result = timed_runs(&opts, &job, item.size, &engines, &root).await;
    let _ = std::fs::remove_dir_all(&root);
    if made_dir {
        // Only removed when empty, so nothing else is ever deleted.
        let _ = std::fs::remove_dir(&opts.dir);
    }
    let times = result?;

    println!();
    for (which, _) in &engines {
        let mut mine: Vec<Duration> = times
            .iter()
            .filter(|(w, _)| w == which)
            .map(|(_, d)| *d)
            .collect();
        mine.sort_unstable();
        let Some(&median) = mine.get(mine.len() / 2) else {
            continue;
        };
        println!(
            "{:<7} median {:>8.1} s  {:>8.1} MB/s",
            which.label(),
            median.as_secs_f64(),
            mb_per_s(item.size, median)
        );
    }
    println!("Both downloads matched byte for byte on every run.");
    Ok(())
}

async fn timed_runs(
    opts: &Options,
    job: &TransferJob,
    size: u64,
    engines: &[(Which, seedsync_transfer::AnyEngine)],
    root: &Path,
) -> Result<Vec<(Which, Duration)>, String> {
    println!(
        "Downloading {} ({:.1} MB) {} time(s) with each engine into {}",
        job.name,
        size as f64 / 1e6,
        opts.runs,
        root.display()
    );
    let mut times = Vec::new();
    for run in 1..=opts.runs {
        // Swap the order each run so neither engine always gets the
        // seedbox's warm cache.
        let mut order: Vec<_> = engines.iter().collect();
        if run % 2 == 0 {
            order.reverse();
        }
        let mut copies = Vec::new();
        for (which, engine) in order {
            let dir = root.join(format!("{}-{run}", which.label()));
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
            let mut job = job.clone();
            job.local_dir = dir.clone();
            let start = Instant::now();
            let transfer = engine
                .start(&job)
                .await
                .map_err(|e| format!("{} could not start: {e}", which.label()))?;
            transfer
                .wait()
                .await
                .map_err(|e| format!("{} failed: {e}", which.label()))?;
            let took = start.elapsed();
            println!(
                "run {run}  {:<7} {:>8.1} s  {:>8.1} MB/s",
                which.label(),
                took.as_secs_f64(),
                mb_per_s(size, took)
            );
            times.push((*which, took));
            copies.push(dir.join(&job.name));
        }
        let [a, b] = copies.as_slice() else {
            return Err("internal error: expected two copies".into());
        };
        let (a, b) = (a.clone(), b.clone());
        let same =
            tokio::task::spawn_blocking(move || Ok::<_, String>(tree_hash(&a)? == tree_hash(&b)?))
                .await
                .map_err(|e| e.to_string())??;
        if !same {
            return Err(format!(
                "run {run}: the two downloads are different. Nothing was changed in your download folder; please report this"
            ));
        }
        for c in &copies {
            if let Some(parent) = c.parent() {
                let _ = std::fs::remove_dir_all(parent);
            }
        }
    }
    Ok(times)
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
        assert_eq!(o.name, "Movie");
        assert_eq!(o.runs, 5);
        assert_eq!(o.dir, PathBuf::from("/data/tmp"));
        assert!(o.config_dir.is_none());
        assert_eq!(parse(&args(&["x"])).unwrap().runs, 3);
    }

    #[test]
    fn bad_options_are_explained() {
        assert!(parse(&args(&[])).is_err());
        assert!(parse(&args(&["a", "b"])).is_err());
        assert!(parse(&args(&["a", "--runs", "0"])).is_err());
        assert!(parse(&args(&["a", "--runs"])).is_err());
        assert!(parse(&args(&["a", "--fast"])).is_err());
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

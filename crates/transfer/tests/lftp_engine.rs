//! lftp engine tests against a real OpenSSH server, with real lftp.
//!
//! Server settings come from `seedsync-test-support` (see its docs). lftp and
//! `ssh`/`ssh-keygen` must be installed. Optional:
//!
//! - `SEEDSYNC_TEST_SMALL_DISK`: a folder on a small (about 10 MB) file
//!   system, to test running out of space mid-download. CI mounts a tmpfs.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use seedsync_core::Secret;
use seedsync_remote::SshClient;
use seedsync_test_support::{FaultProxy, RemoteDir, Server, T, server, sh};
use seedsync_transfer::{
    LftpAuth, LftpConfig, LftpEngine, TransferErrorKind as K, TransferJob, lftp_version, progress,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A name with every character lftp or a shell might treat specially.
const AWKWARD: &str = r#"we*ird [1] "q" 's\ $HOME; #&!|>.txt"#;
const BIG_MB: u64 = 40;

struct Fixture {
    _remote: RemoteDir,
    remote_root: String,
    local: tempfile::TempDir,
    known_hosts: PathBuf,
    /// The server's public key, as SeedSync pins it.
    host_key: String,
    /// sha256 of every remote file, by path relative to the root.
    sums: Vec<(String, String)>,
}

async fn fixture(s: &Server) -> Fixture {
    let mut c = SshClient::new(s.target());
    let remote = RemoteDir::new(&mut c).await;
    let q = seedsync_remote::ssh::shell_quote(&remote.path);
    let awk = seedsync_remote::ssh::shell_quote(AWKWARD);
    sh(
        &mut c,
        &format!(
            "cd {q} && head -c {} /dev/urandom > big.bin && \
             mkdir -p 'Show S01/Sub' && \
             head -c 300000 /dev/urandom > 'Show S01/e01.mkv' && \
             head -c 2000000 /dev/urandom > 'Show S01/Sub/e02.mkv' && \
             head -c 10 /dev/urandom > 'Show S01/'{awk} && \
             : > 'Show S01/empty' && \
             head -c 1234 /dev/urandom > {awk}",
            BIG_MB * 1024 * 1024
        ),
    )
    .await;
    let out = c
        .exec(
            &format!("cd {q} && find . -type f -exec sha256sum {{}} +"),
            T,
        )
        .await
        .unwrap();
    assert!(out.success(), "{}", out.stderr_text());
    let mut sums: Vec<(String, String)> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| {
            // sha256sum escapes names with a backslash by prefixing the line
            // with '\'; the awkward name does that.
            let escaped = l.starts_with('\\');
            let l = l.trim_start_matches('\\');
            let (sum, path) = l.split_once("  ").unwrap();
            let mut path = path.trim_start_matches("./").to_owned();
            if escaped {
                path = path.replace("\\\\", "\\");
            }
            (path, sum.to_owned())
        })
        .collect();
    sums.sort();
    c.close().await;
    let local = tempfile::tempdir().unwrap();
    // A space in the path proves it is quoted all the way through to ssh.
    let kh_dir = local.path().join("ssh state");
    std::fs::create_dir(&kh_dir).unwrap();
    std::fs::create_dir(local.path().join("downloads")).unwrap();
    Fixture {
        remote_root: remote.path.clone(),
        _remote: remote,
        known_hosts: kh_dir.join("known hosts"),
        host_key: s.public_key().await,
        local,
        sums,
    }
}

impl Fixture {
    fn downloads(&self) -> PathBuf {
        self.local.path().join("downloads")
    }

    fn config(&self, s: &Server) -> LftpConfig {
        self.config_via(s, &s.host, s.port)
    }

    fn config_via(&self, s: &Server, host: &str, port: u16) -> LftpConfig {
        let mut c = LftpConfig::new(
            host,
            port,
            &s.user,
            LftpAuth::Password(Secret::new(&s.password)),
            self.known_hosts.clone(),
        );
        c.host_key = Some(self.host_key.clone());
        c.net_timeout = Duration::from_secs(10);
        c.reconnect_base = Duration::from_secs(1);
        c.max_retries = 5;
        c.stop_grace = Duration::from_secs(3);
        c
    }

    fn job(&self, name: &str, is_dir: bool) -> TransferJob {
        TransferJob {
            name: name.into(),
            is_dir,
            remote_dir: self.remote_root.clone(),
            local_dir: self.downloads(),
            expected_size: None,
            connections_per_file: 4,
            parallel_files: 2,
            connection_limit: 0,
            use_temp_file: false,
            files: Vec::new(),
        }
    }

    /// Checks every downloaded file under `prefix` against the remote sums.
    fn assert_matches(&self, prefix: &str) {
        let mut checked = 0;
        for (path, sum) in &self.sums {
            if path == prefix || path.starts_with(&format!("{prefix}/")) {
                let local = self.downloads().join(path);
                assert_eq!(sha256(&local), *sum, "{path}");
                checked += 1;
            }
        }
        assert!(checked > 0, "nothing under {prefix}");
    }
}

fn sha256(path: &Path) -> String {
    let data = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// True once no live process is left in lftp's process group. The engine
/// SIGKILLs the group as it returns; a killed process can take a moment to
/// be gone and, until its new parent reaps it, stays as a zombie that
/// `kill(-pgid, 0)` still finds. Zombies are dead, so they don't count;
/// anything still running after 5 s is listed in the failure.
fn group_gone(pid: u32) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let live = live_in_group(pid);
        if live.is_empty() {
            return true;
        }
        if std::time::Instant::now() > deadline {
            eprintln!("still running in lftp's process group {pid}: {live:?}");
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Processes in process group `pgid` that aren't zombies, as
/// "pid state command".
fn live_in_group(pgid: u32) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return out;
    };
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
        let Some((head, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let f: Vec<&str> = rest.split_whitespace().collect();
        // Fields after the name: state, ppid, pgrp.
        let (Some(state), Some(group)) = (f.first(), f.get(2)) else {
            continue;
        };
        if group.parse::<u32>().ok() == Some(pgid) && *state != "Z" && *state != "X" {
            let name = head.split_once('(').map_or("", |(_, n)| n);
            out.push(format!("{pid} {state} {name}"));
        }
    }
    out
}

async fn wait_for_bytes(dir: &Path, name: &str, min: u64) {
    let deadline = Instant::now() + T;
    loop {
        let (d, n) = (dir.to_owned(), name.to_owned());
        let have = tokio::task::spawn_blocking(move || progress::local_bytes(&d, &n, true))
            .await
            .unwrap();
        if have >= min {
            return;
        }
        assert!(Instant::now() < deadline, "download never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn reports_its_version() {
    // lftp is installed where the server tests run.
    if server().is_none() {
        return;
    }
    let v = lftp_version(Path::new("lftp")).await.unwrap();
    assert!(v.starts_with('4'), "{v}");
}

#[tokio::test]
async fn file_download_is_exact() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = LftpEngine::new(f.config(&s));
    let started = Instant::now();
    let t = engine.start(&f.job("big.bin", false)).await.unwrap();
    let pid = t.pid().unwrap();
    t.wait().await.unwrap();
    let secs = started.elapsed().as_secs_f64();
    eprintln!(
        "{BIG_MB} MB in {secs:.2}s ({:.0} MB/s)",
        BIG_MB as f64 / secs
    );
    f.assert_matches("big.bin");
    assert!(group_gone(pid), "lftp or ssh left running");
    // ssh was handed exactly the pinned key, under SeedSync's alias.
    assert_eq!(
        std::fs::read_to_string(&f.known_hosts).unwrap(),
        format!("seedsync-seedbox {}\n", f.host_key)
    );
    assert!(!f.downloads().join("big.bin.lftp-pget-status").exists());
}

#[tokio::test]
async fn folder_download_is_exact() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = LftpEngine::new(f.config(&s));
    engine
        .start(&f.job("Show S01", true))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches("Show S01");
    assert!(f.downloads().join("Show S01/empty").is_file());
}

/// lftp 4.9 ignores its own `net:connection-limit`, so the engine has to
/// keep the limit, for single files and for files inside a folder.
#[tokio::test]
async fn never_opens_more_connections_than_the_limit() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mut c = SshClient::new(s.target());
    let q = seedsync_remote::ssh::shell_quote(&f.remote_root);
    sh(
        &mut c,
        &format!(
            "cd {q} && mkdir Season && for i in 1 2 3 4; do \
             head -c 6000000 big.bin > Season/e$i.mkv; done"
        ),
    )
    .await;
    c.close().await;

    let peak = async |name: &str, is_dir: bool, limit: u32| {
        let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
        // Slow enough that connections overlap.
        proxy.set_latency(5);
        let mut job = f.job(name, is_dir);
        job.parallel_files = 4;
        job.connections_per_file = 4;
        job.connection_limit = limit;
        LftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port))
            .start(&job)
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        proxy.peak_connections()
    };
    let folder = peak("Season", true, 6).await;
    let file = peak("big.bin", false, 3).await;
    // Enough to show the connections really ran side by side.
    assert!((4..=6).contains(&folder), "folder: {folder} open, limit 6");
    assert!((2..=3).contains(&file), "file: {file} open, limit 3");
    f.assert_matches("big.bin");
    let first = sha256(&f.downloads().join("Season/e1.mkv"));
    for i in 2..=4 {
        let e = f.downloads().join(format!("Season/e{i}.mkv"));
        assert_eq!(sha256(&e), first, "{}", e.display());
    }
}

#[tokio::test]
async fn awkward_names_and_temp_files() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = LftpEngine::new(f.config(&s));
    let mut job = f.job(AWKWARD, false);
    job.use_temp_file = true;
    engine.start(&job).await.unwrap().wait().await.unwrap();
    f.assert_matches(AWKWARD);
    // The engine's claim on the download stays until the supervisor has
    // checked it; nothing else may be left.
    let left: Vec<_> = std::fs::read_dir(f.downloads())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != seedsync_core::JOBS_DIR)
        .collect();
    assert_eq!(left, [AWKWARD], "temp file must be renamed");
    assert!(seedsync_transfer::partial::owns(
        &f.downloads(),
        AWKWARD,
        false
    ));

    let mut job = f.job("Show S01", true);
    job.use_temp_file = true;
    engine.start(&job).await.unwrap().wait().await.unwrap();
    f.assert_matches("Show S01");
}

#[tokio::test]
async fn stop_then_resume() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    // Slow the link so the stop lands mid-download.
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(5);
    let slow = LftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
    let mut job = f.job("big.bin", false);
    job.connections_per_file = 1;
    let t = slow.start(&job).await.unwrap();
    let pid = t.pid().unwrap();
    let stop = t.stop_handle();
    let waiter = tokio::spawn(t.wait());
    wait_for_bytes(&f.downloads(), "big.bin", 256 * 1024).await;
    stop.stop();
    let err = waiter.await.unwrap().unwrap_err();
    assert_eq!(err.kind, K::Stopped, "{err}");
    assert!(group_gone(pid), "lftp or ssh left running after stop");
    let partial = std::fs::metadata(f.downloads().join("big.bin"))
        .unwrap()
        .len();
    assert!(
        partial < BIG_MB * 1024 * 1024,
        "stopped too late to test resume"
    );

    // Resume at full speed; the result must be byte-exact.
    let fast = LftpEngine::new(f.config(&s));
    fast.start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches("big.bin");
}

#[tokio::test]
async fn survives_a_cut_link() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(2);
    let engine = LftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
    let mut job = f.job("big.bin", false);
    job.connections_per_file = 2;
    let t = engine.start(&job).await.unwrap();
    let waiter = tokio::spawn(t.wait());
    wait_for_bytes(&f.downloads(), "big.bin", 256 * 1024).await;
    proxy.cut_all().await;
    proxy.set_latency(0);
    // lftp reconnects by itself and resumes.
    waiter.await.unwrap().unwrap();
    f.assert_matches("big.bin");
}

#[tokio::test]
async fn seedbox_down_for_a_while_is_temporary() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_refusing(true);
    let mut config = f.config_via(&s, "127.0.0.1", proxy.port);
    config.max_retries = 1;
    let started = Instant::now();
    let err = LftpEngine::new(config)
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert_eq!(err.kind, K::Temporary, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "gave up too slowly"
    );
}

#[tokio::test]
async fn wrong_password_is_auth() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mut config = f.config(&s);
    config.auth = LftpAuth::Password(Secret::new("definitely-wrong"));
    let started = Instant::now();
    let err = LftpEngine::new(config)
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert_eq!(err.kind, K::Auth, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "auth failure must not retry for long"
    );
}

#[tokio::test]
async fn missing_remote_file() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = LftpEngine::new(f.config(&s));
    for (name, is_dir) in [("nope.bin", false), ("No Folder", true)] {
        let err = engine
            .start(&f.job(name, is_dir))
            .await
            .unwrap()
            .wait()
            .await
            .unwrap_err();
        assert_eq!(err.kind, K::RemoteMissing, "{name}: {err}");
    }
}

#[tokio::test]
async fn changed_host_key_is_refused() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    // Record a different ed25519 key for the server.
    let keydir = tempfile::tempdir().unwrap();
    let key = keydir.path().join("k");
    let st = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(st.success());
    let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let mut config = f.config(&s);
    config.host_key = Some(public.trim().to_owned());
    let err = LftpEngine::new(config)
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert_eq!(err.kind, K::HostKeyChanged, "{err}");
    assert!(!f.downloads().join("big.bin").exists());
}

/// lftp never trusts a key on its own: with no pinned key yet, the
/// download waits for a scan instead of connecting.
#[tokio::test]
async fn no_pinned_key_waits() {
    let dir = tempfile::tempdir().unwrap();
    let config = LftpConfig::new(
        "127.0.0.1",
        22,
        "x",
        LftpAuth::Key(Vec::new()),
        dir.path().join("kh"),
    );
    let job = TransferJob {
        name: "x".into(),
        is_dir: false,
        remote_dir: "/".into(),
        local_dir: dir.path().to_owned(),
        expected_size: None,
        connections_per_file: 1,
        parallel_files: 1,
        connection_limit: 0,
        use_temp_file: false,
        files: Vec::new(),
    };
    let err = LftpEngine::new(config).start(&job).await.unwrap_err();
    assert_eq!(err.kind, K::Temporary, "{err}");
    assert!(err.message.contains("verify"), "{err}");
    assert!(!dir.path().join("kh").exists());
}

#[tokio::test]
async fn key_login() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let keydir = tempfile::tempdir().unwrap();
    let key = keydir.path().join("id key");
    let st = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(st.success());
    let public = std::fs::read_to_string(keydir.path().join("id key.pub")).unwrap();
    let mut c = SshClient::new(s.target());
    sh(
        &mut c,
        &format!(
            "mkdir -p ~/.ssh && chmod 700 ~/.ssh && echo {} >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys",
            seedsync_remote::ssh::shell_quote(public.trim())
        ),
    )
    .await;
    c.close().await;
    let mut config = f.config(&s);
    config.auth = LftpAuth::Key(vec![key]);
    LftpEngine::new(config)
        .start(&f.job(AWKWARD, false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches(AWKWARD);
}

#[tokio::test]
async fn not_enough_space_is_caught_before_starting() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mut job = f.job("big.bin", false);
    job.expected_size = Some(u64::MAX / 2);
    let err = LftpEngine::new(f.config(&s)).start(&job).await.unwrap_err();
    assert_eq!(err.kind, K::DiskFull, "{err}");
    job.local_dir = f.local.path().join("no such folder");
    job.expected_size = Some(1);
    let err = LftpEngine::new(f.config(&s)).start(&job).await.unwrap_err();
    assert_eq!(err.kind, K::LocalPermission, "{err}");
}

#[tokio::test]
async fn disk_filling_up_mid_download_stops_lftp() {
    let Some(s) = server() else { return };
    let Some(small) = std::env::var_os("SEEDSYNC_TEST_SMALL_DISK") else {
        eprintln!("skipping: SEEDSYNC_TEST_SMALL_DISK not set");
        return;
    };
    let f = fixture(&s).await;
    let target = tempfile::tempdir_in(small).unwrap();
    let mut job = f.job("big.bin", false);
    job.local_dir = target.path().to_owned();
    let t = LftpEngine::new(f.config(&s)).start(&job).await.unwrap();
    let pid = t.pid().unwrap();
    // lftp alone would hang here forever.
    let err = tokio::time::timeout(Duration::from_secs(60), t.wait())
        .await
        .expect("disk full was not detected")
        .unwrap_err();
    assert_eq!(err.kind, K::DiskFull, "{err}");
    assert!(group_gone(pid));
}

#[tokio::test]
async fn unwritable_local_folder() {
    let Some(s) = server() else { return };
    if rustix::process::geteuid().is_root() {
        eprintln!("skipping: root ignores folder permissions");
        return;
    }
    let f = fixture(&s).await;
    let ro = f.local.path().join("read-only");
    std::fs::create_dir(&ro).unwrap();
    let mut perms = std::fs::metadata(&ro).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&ro, perms).unwrap();
    let mut job = f.job(AWKWARD, false);
    job.local_dir = ro;
    // Refused when the download claims its target, before anything runs,
    // or by the engine itself: either way a permission error.
    let err = match LftpEngine::new(f.config(&s)).start(&job).await {
        Ok(t) => t.wait().await.unwrap_err(),
        Err(e) => e,
    };
    assert_eq!(err.kind, K::LocalPermission, "{err}");
}

#[tokio::test]
async fn missing_lftp_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = LftpConfig::new(
        "127.0.0.1",
        22,
        "x",
        LftpAuth::Key(Vec::new()),
        dir.path().join("kh"),
    );
    config.host_key = Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA".into());
    config.lftp_path = dir.path().join("no-lftp-here");
    let job = TransferJob {
        name: "x".into(),
        is_dir: false,
        remote_dir: "/".into(),
        local_dir: dir.path().to_owned(),
        expected_size: None,
        connections_per_file: 1,
        parallel_files: 1,
        connection_limit: 0,
        use_temp_file: false,
        files: Vec::new(),
    };
    let err = LftpEngine::new(config).start(&job).await.unwrap_err();
    assert_eq!(err.kind, K::EngineMissing, "{err}");
}

/// Runs a download and stops it after `after`. True if it was stopped,
/// false if it finished first.
async fn run_and_stop(engine: &LftpEngine, job: &TransferJob, after: Duration) -> bool {
    let t = engine.start(job).await.unwrap();
    let stop = t.stop_handle();
    let waiter = tokio::spawn(t.wait());
    tokio::time::sleep(after).await;
    stop.stop();
    match waiter.await.unwrap() {
        Ok(()) => false,
        Err(e) => {
            assert_eq!(e.kind, K::Stopped, "{e}");
            true
        }
    }
}

/// Started with `-c`, lftp saves its resume status only after 10 s, while
/// its connections already write all over the file. Stopped in between,
/// `pget -c` used to resume at the file's end and finish with zeros in the
/// gaps, reporting success. Stops land in that window here, both on a fresh
/// download and on a resumed one.
#[tokio::test]
async fn stopped_before_lftp_saves_its_status_resumes_without_gaps() {
    let Some(s) = server() else { return };
    for round in 0..4 {
        let f = fixture(&s).await;
        let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
        proxy.set_latency(20 + 10 * (round % 3));
        let slow = LftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
        let job = f.job("big.bin", false);
        // Stopped twice, well inside the 10 s: once fresh, once resumed.
        for after_ms in [700 + 400 * round, 900 + 300 * round] {
            assert!(
                run_and_stop(&slow, &job, Duration::from_millis(after_ms)).await,
                "finished before the stop"
            );
        }
        LftpEngine::new(f.config(&s))
            .start(&job)
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        f.assert_matches("big.bin");
        assert!(!f.downloads().join("big.bin.lftp-pget-status").exists());
    }
}

/// The same at many moments, from before lftp has even connected to well
/// into the download, with and without temporary names.
#[tokio::test]
async fn stopped_at_any_moment_resumes_byte_exact() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(30);
    let slow = LftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
    let fast = LftpEngine::new(f.config(&s));
    let want = &f.sums.iter().find(|(p, _)| p == "big.bin").unwrap().1;
    let moments: Vec<u64> = (0..16).map(|i| 100 + 200 * i).collect();
    for group in moments.chunks(4) {
        let mut running = tokio::task::JoinSet::new();
        for &ms in group {
            let (slow, fast) = (slow.clone(), fast.clone());
            let mut job = f.job("big.bin", false);
            job.local_dir = f.downloads().join(ms.to_string());
            job.use_temp_file = ms % 400 == 100;
            std::fs::create_dir(&job.local_dir).unwrap();
            running.spawn(async move {
                let mut stops = 0;
                for after in [ms, 800] {
                    if !run_and_stop(&slow, &job, Duration::from_millis(after)).await {
                        break;
                    }
                    stops += 1;
                }
                assert!(stops > 0, "finished before the stop at {ms} ms");
                fast.start(&job).await.unwrap().wait().await.unwrap();
                (ms, job.local_dir)
            });
        }
        while let Some(done) = running.join_next().await {
            let (ms, dir) = done.unwrap();
            assert_eq!(sha256(&dir.join("big.bin")), *want, "stopped at {ms} ms");
            // Besides the download, only SeedSync's claim on it, which the
            // supervisor ends once it is checked.
            let left: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .filter(|n| n != ".seedsync-jobs")
                .collect();
            assert_eq!(
                left.len(),
                1,
                "files left behind after a stop at {ms} ms: {left:?}"
            );
        }
    }
}

/// `mirror -c` continues a file that is already there with `pget -c`, so a
/// folder download has the same gap when the file has no status yet: one
/// lftp had only just created, or one a single connection had begun.
#[tokio::test]
async fn folder_stopped_early_resumes_without_gaps() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let q = seedsync_remote::ssh::shell_quote(&f.remote_root);
    let mut c = SshClient::new(s.target());
    // Older than the local copy, or mirror starts the file over.
    sh(
        &mut c,
        &format!(
            "cd {q} && mkdir Pack && cp big.bin Pack/a.bin && cp big.bin Pack/b.bin && \
             touch -d '2020-01-01' Pack/a.bin Pack/b.bin"
        ),
    )
    .await;
    // The start of the file, the way one connection leaves it.
    let head = c
        .exec(&format!("head -c 200000 {q}/big.bin"), T)
        .await
        .unwrap()
        .stdout;
    c.close().await;
    let pack = f.downloads().join("Pack");
    // SeedSync's own download, left by an earlier start (and named when
    // that start ended).
    seedsync_transfer::partial::claim(&f.downloads(), "Pack").unwrap();
    std::fs::create_dir(&pack).unwrap();
    std::fs::write(pack.join("a.bin"), b"").unwrap();
    std::fs::write(pack.join("b.bin"), head).unwrap();
    seedsync_transfer::partial::stamp(&f.downloads(), "Pack").unwrap();

    let mut job = f.job("Pack", true);
    let size = BIG_MB * 1024 * 1024;
    job.files = vec![("a.bin".into(), size), ("b.bin".into(), size)];
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(30);
    let slow = LftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
    assert!(run_and_stop(&slow, &job, Duration::from_millis(2500)).await);
    assert!(
        std::fs::metadata(pack.join("a.bin")).unwrap().len() > 0,
        "stopped too early to test resume"
    );
    LftpEngine::new(f.config(&s))
        .start(&job)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let want = &f.sums.iter().find(|(p, _)| p == "big.bin").unwrap().1;
    for name in ["a.bin", "b.bin"] {
        assert_eq!(sha256(&pack.join(name)), *want, "{name}");
    }
    assert_eq!(std::fs::read_dir(&pack).unwrap().count(), 2, "files left");
}

/// A finished file of the user's under a seedbox name, with holes like a
/// disk image, keeps every byte: holes are no proof that lftp left them.
#[tokio::test]
async fn a_users_own_file_with_holes_is_left_alone() {
    use std::os::unix::fs::FileExt;
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let own = f.downloads().join("big.bin");
    let file = std::fs::File::create(&own).unwrap();
    file.write_all_at(&[7; 300_000], 0).unwrap();
    file.write_all_at(&[9; 500_000], 8 * 1024 * 1024).unwrap();
    file.set_len(BIG_MB * 1024 * 1024).unwrap();
    drop(file);
    let before = sha256(&own);
    let mut job = f.job("big.bin", false);
    job.expected_size = Some(BIG_MB * 1024 * 1024);
    job.files = vec![(PathBuf::new(), BIG_MB * 1024 * 1024)];
    // Not SeedSync's: never started on (the supervisor fetches beside it).
    let err = LftpEngine::new(f.config(&s)).start(&job).await.unwrap_err();
    assert_eq!(err.kind, K::LocalExists, "{err}");
    assert_eq!(sha256(&own), before, "the user's file was changed");
    assert!(!f.downloads().join("big.bin.lftp-pget-status").exists());
}

/// Over one connection lftp neither reads nor removes a status file, so a
/// resumed download must not leave one: SeedSync would take the finished
/// file for a partial one.
#[tokio::test]
async fn one_connection_resumes_without_leaving_a_status_file() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(5);
    let slow = LftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
    let mut job = f.job("big.bin", false);
    job.connections_per_file = 1;
    assert!(run_and_stop(&slow, &job, Duration::from_millis(1500)).await);
    let have = std::fs::metadata(f.downloads().join("big.bin"))
        .unwrap()
        .len();
    assert!(have > 0, "stopped too early to test resume");
    LftpEngine::new(f.config(&s))
        .start(&job)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches("big.bin");
    assert_eq!(
        progress::local_bytes(&f.downloads(), "big.bin", false),
        BIG_MB * 1024 * 1024
    );
}

/// dot's review: a file the seedbox won't let us read is not "missing"
/// (that drops it from the queue); it is a permission error, retried.
#[tokio::test]
async fn unreadable_remote_file_is_a_permission_error() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mut c = SshClient::new(s.target());
    let q = seedsync_remote::ssh::shell_quote(&f.remote_root);
    sh(
        &mut c,
        &format!("cd {q} && head -c 1000 /dev/urandom > locked.bin && chmod 000 locked.bin"),
    )
    .await;
    let err = LftpEngine::new(f.config(&s))
        .start(&f.job("locked.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    sh(&mut c, &format!("chmod 644 {q}/locked.bin")).await;
    c.close().await;
    assert_eq!(err.kind, K::RemotePermission, "{err}");
    assert!(err.kind.is_retryable());
}

/// A folder resumed with one connection per file: lftp's mirror then
/// fetches each file with a plain `get -c`, which ignores the status file
/// an earlier run with more connections left and carries on at the file's
/// end, over the gaps (seen with lftp 4.9.3, exit 0). The file is cut back
/// to the part done from the start first, so it comes out exact, with and
/// without temporary names, and no status file is left behind.
#[tokio::test]
async fn a_folder_resumed_with_one_connection_has_no_gaps() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = LftpEngine::new(f.config(&s));
    let mut job = f.job("Show S01", true);
    job.files = vec![
        (PathBuf::from("e01.mkv"), 300_000),
        (PathBuf::from("Sub/e02.mkv"), 2_000_000),
        (PathBuf::from(AWKWARD), 10),
        (PathBuf::from("empty"), 0),
    ];
    // An older file on the seedbox than here: only then does mirror -c
    // continue a file instead of fetching it whole.
    let mut c = SshClient::new(s.target());
    sh(
        &mut c,
        &format!(
            "touch -d 2020-01-01 {}/'Show S01/Sub/e02.mkv'",
            seedsync_remote::ssh::shell_quote(&f.remote_root)
        ),
    )
    .await;
    c.close().await;
    engine.start(&job).await.unwrap().wait().await.unwrap();
    let e02 = f.downloads().join("Show S01/Sub/e02.mkv");
    let whole = std::fs::read(&e02).unwrap();
    for temp in [false, true] {
        // As a stopped run with 4 connections per file leaves it: the
        // first chunk done to 600 000, the third written, the second and
        // fourth not, and lftp's status file saying so.
        let part = if temp {
            std::fs::remove_file(&e02).unwrap();
            f.downloads().join("Show S01/Sub/e02.mkv.lftp")
        } else {
            e02.clone()
        };
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut out = std::fs::File::create(&part).unwrap();
            out.write_all(&whole[..600_000]).unwrap();
            out.seek(SeekFrom::Start(1_000_000)).unwrap();
            out.write_all(&whole[1_000_000..1_600_000]).unwrap();
        }
        let status = seedsync_transfer::partial::status_path(&part);
        std::fs::write(
            &status,
            "size=2000000\n0.pos=600000\n0.limit=1000000\n1.pos=1600000\n1.limit=2000000\n",
        )
        .unwrap();
        let mut one = job.clone();
        one.connections_per_file = 1;
        one.use_temp_file = temp;
        engine.start(&one).await.unwrap().wait().await.unwrap();
        f.assert_matches("Show S01");
        assert!(!status.exists(), "temp={temp}: status file left behind");
    }
}

/// Stops a folder with several connections per file, then resumes it under
/// a limit whose split leaves each file one connection. lftp would then
/// ignore its status files and leave gaps.
#[tokio::test]
async fn folder_resumes_whole_after_the_limit_was_lowered() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let q = seedsync_remote::ssh::shell_quote(&f.remote_root);
    let names = ["1.bin", "2.bin", "3.bin", "4.bin", "5.bin"];
    let mut c = SshClient::new(s.target());
    // Older than the local copy, or mirror starts the file over.
    sh(
        &mut c,
        &format!(
            "cd {q} && mkdir Five && for n in {}; do cp big.bin Five/$n; done && \
             touch -d '2020-01-01' Five/*",
            names.join(" ")
        ),
    )
    .await;
    c.close().await;

    let mut job = f.job("Five", true);
    let size = BIG_MB * 1024 * 1024;
    job.files = names.iter().map(|n| (n.into(), size)).collect();
    job.parallel_files = 5;
    job.connections_per_file = 4;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(50);
    let slow = LftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
    assert!(run_and_stop(&slow, &job, Duration::from_millis(3000)).await);
    let five = f.downloads().join("Five");
    for name in names {
        let status = five.join(format!("{name}.lftp-pget-status"));
        assert!(status.exists(), "{name} wasn't stopped half way");
    }

    job.connection_limit = 5;
    assert_eq!(job.connection_split(), (5, 1));
    LftpEngine::new(f.config(&s))
        .start(&job)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let want = &f.sums.iter().find(|(p, _)| p == "big.bin").unwrap().1;
    for name in names {
        assert_eq!(sha256(&five.join(name)), *want, "{name}");
    }
    assert_eq!(std::fs::read_dir(&five).unwrap().count(), 5, "files left");
}

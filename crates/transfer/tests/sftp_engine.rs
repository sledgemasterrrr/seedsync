//! Native SFTP engine tests against a real OpenSSH server.
//!
//! Server settings come from `seedsync-test-support` (see its docs). The
//! cross-engine tests also need lftp. `SEEDSYNC_TEST_SMALL_DISK` enables the
//! full-disk test, as for the lftp tests.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use seedsync_core::Secret;
use seedsync_remote::{Auth, SshClient};
use seedsync_test_support::{FaultProxy, RemoteDir, Server, T, server, sh};
use seedsync_transfer::{
    LftpAuth, LftpConfig, LftpEngine, SftpConfig, SftpEngine, TransferErrorKind as K, TransferJob,
    progress,
};
use sha2::{Digest, Sha256};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Characters a shell or lftp would treat specially, plus a line break,
/// which lftp can't download at all.
const AWKWARD: &str = "we*ird [1] \"q\" 's\\ $HOME; #&!|>\nline two.txt";
const BIG_MB: u64 = 40;

struct Fixture {
    _remote: RemoteDir,
    remote_root: String,
    local: tempfile::TempDir,
    /// The server's public key, as SeedSync pins it.
    host_key: String,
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
             head -c 5000001 /dev/urandom > odd.bin && \
             mkdir -p 'Show S01/Sub/Deeper' 'Show S01/Empty Dir' && \
             head -c 300000 /dev/urandom > 'Show S01/e01.mkv' && \
             head -c 3000000 /dev/urandom > 'Show S01/Sub/e02.mkv' && \
             head -c 70000 /dev/urandom > 'Show S01/Sub/Deeper/e03.mkv' && \
             : > 'Show S01/empty' && \
             ln -s e01.mkv 'Show S01/link.mkv' && \
             head -c 1234 /dev/urandom > {awk}",
            BIG_MB * 1024 * 1024
        ),
    )
    .await;
    // Checksums by relative path, computed with a NUL-safe format.
    let out = c
        .exec(
            &format!(
                "cd {q} && find . -type f -print0 | while IFS= read -r -d '' f; do \
                 printf '%s\\0%s\\0' \"$(sha256sum < \"$f\" | cut -d' ' -f1)\" \"$f\"; done"
            ),
            T,
        )
        .await
        .unwrap();
    assert!(out.success(), "{}", out.stderr_text());
    let text = String::from_utf8(out.stdout).unwrap();
    let parts: Vec<&str> = text.split('\0').filter(|p| !p.is_empty()).collect();
    let mut sums: Vec<(String, String)> = parts
        .chunks(2)
        .map(|c| (c[1].trim_start_matches("./").to_owned(), c[0].to_owned()))
        .collect();
    sums.sort();
    c.close().await;
    let local = tempfile::tempdir().unwrap();
    std::fs::create_dir(local.path().join(seedsync_core::FETCH_DIR)).unwrap();
    Fixture {
        remote_root: remote.path.clone(),
        _remote: remote,
        local,
        host_key: s.public_key().await,
        sums,
    }
}

impl Fixture {
    /// Where the tests download: a folder named like SeedSync's fetch
    /// folder. Since dot's fifth review, leftovers that are only probably
    /// SeedSync's (a hard kill before the engine named its file, lftp's
    /// records from before claims) are continued only there: the
    /// supervisor copies them in first (`fetch::seed`). In any other
    /// folder the engines leave them alone; see
    /// `a_probably_own_file_elsewhere_is_never_written_to`.
    fn downloads(&self) -> PathBuf {
        self.local.path().join(seedsync_core::FETCH_DIR)
    }

    fn config(&self, s: &Server) -> SftpConfig {
        self.config_via(s, &s.host, s.port)
    }

    fn config_via(&self, s: &Server, host: &str, port: u16) -> SftpConfig {
        let mut c = SftpConfig::new(s.target_via(host, port));
        c.retry_base = Duration::from_millis(500);
        c.request_timeout = Duration::from_secs(10);
        c.max_retries = 5;
        c
    }

    fn lftp(&self, s: &Server) -> LftpEngine {
        let mut c = LftpConfig::new(
            &s.host,
            s.port,
            &s.user,
            LftpAuth::Password(Secret::new(&s.password)),
            self.local.path().join("known_hosts"),
        );
        c.host_key = Some(self.host_key.clone());
        c.net_timeout = Duration::from_secs(10);
        c.reconnect_base = Duration::from_secs(1);
        LftpEngine::new(c)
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

    async fn remote_mtime(&self, s: &Server, rel: &str) -> u64 {
        let mut c = SshClient::new(s.target());
        let p = seedsync_remote::ssh::shell_quote(&format!("{}/{rel}", self.remote_root));
        let out = c.exec(&format!("stat -c %Y {p}"), T).await.unwrap();
        c.close().await;
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
}

fn sha256(path: &Path) -> String {
    let data = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn mtime(path: &Path) -> u64 {
    std::fs::metadata(path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn file_download_is_exact() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = SftpEngine::new(f.config(&s));
    for name in ["big.bin", "odd.bin"] {
        let started = Instant::now();
        engine
            .start(&f.job(name, false))
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let secs = started.elapsed().as_secs_f64();
        eprintln!("native: {name} in {secs:.2}s");
        f.assert_matches(name);
        assert!(
            !f.downloads()
                .join(format!("{name}.lftp-pget-status"))
                .exists()
        );
        assert_eq!(
            mtime(&f.downloads().join(name)),
            f.remote_mtime(&s, name).await,
            "keeps the seedbox's date, like lftp"
        );
    }
    // Leaves nothing but the files (and its claim on them, which the
    // supervisor ends once they are checked).
    let mut left: Vec<_> = std::fs::read_dir(f.downloads())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != seedsync_core::JOBS_DIR)
        .collect();
    left.sort();
    assert_eq!(left, ["big.bin", "odd.bin"]);
}

#[tokio::test]
async fn folder_download_is_exact() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mut job = f.job("Show S01", true);
    // Fewer connections than files x connections: must still finish.
    job.connection_limit = 3;
    SftpEngine::new(f.config(&s))
        .start(&job)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches("Show S01");
    let d = f.downloads().join("Show S01");
    assert!(d.join("empty").is_file());
    assert!(d.join("Empty Dir").is_dir());
    assert!(
        !d.join("link.mkv").exists(),
        "links are skipped, as the seedbox scan skips them"
    );
}

#[tokio::test]
async fn awkward_names_and_temp_files() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = SftpEngine::new(f.config(&s));
    let mut job = f.job(AWKWARD, false);
    job.use_temp_file = true;
    engine.start(&job).await.unwrap().wait().await.unwrap();
    f.assert_matches(AWKWARD);
    let left: Vec<_> = std::fs::read_dir(f.downloads())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != seedsync_core::JOBS_DIR)
        .collect();
    assert_eq!(left, [AWKWARD], "temp file must be renamed");

    let mut job = f.job("Show S01", true);
    job.use_temp_file = true;
    engine.start(&job).await.unwrap().wait().await.unwrap();
    f.assert_matches("Show S01");
}

#[tokio::test]
async fn progress_shows_while_downloading_and_stop_then_resume() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(5);
    let slow = SftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
    let t = slow.start(&f.job("big.bin", false)).await.unwrap();
    let stop = t.stop_handle();
    let waiter = tokio::spawn(t.wait());
    // The status file makes the local scan show real progress, not the
    // sparse file's length.
    wait_for_bytes(&f.downloads(), "big.bin", 512 * 1024).await;
    let shown = progress::local_bytes(&f.downloads(), "big.bin", false);
    assert!(shown < BIG_MB * 1024 * 1024, "shown {shown}");
    stop.stop();
    let started = Instant::now();
    let err = waiter.await.unwrap().unwrap_err();
    assert_eq!(err.kind, K::Stopped, "{err}");
    assert!(started.elapsed() < Duration::from_secs(5), "stop was slow");
    assert!(f.downloads().join("big.bin.lftp-pget-status").exists());

    SftpEngine::new(f.config(&s))
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches("big.bin");
    assert!(!f.downloads().join("big.bin.lftp-pget-status").exists());
}

/// Review finding 3: a partial file whose bytes aren't the seedbox file's
/// (same name, different file) is not resumed, with or without a source
/// record, and the result is exact.
#[tokio::test]
async fn resume_never_mixes_two_different_files() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = SftpEngine::new(f.config(&s));
    let size = 5_000_001u64;
    let half = size / 2;
    let local = f.downloads().join("odd.bin");
    let status = f.downloads().join("odd.bin.lftp-pget-status");
    let record = f
        .downloads()
        .join(".seedsync-source-odd.bin.lftp-pget-status");
    let remote_t = f.remote_mtime(&s, "odd.bin").await;
    for case in ["no record", "record for another date"] {
        // Half a file of the right length but the wrong bytes.
        std::fs::write(&local, vec![0xAB; half as usize]).unwrap();
        std::fs::write(
            &status,
            format!("size={size}\n0.pos={half}\n0.limit={size}\n"),
        )
        .unwrap();
        if case == "no record" {
            let _ = std::fs::remove_file(&record);
        } else {
            std::fs::write(
                &record,
                format!("seedsync-source 1\nsize={size}\nmtime={}\n", remote_t - 60),
            )
            .unwrap();
        }
        engine
            .start(&f.job("odd.bin", false))
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        f.assert_matches("odd.bin");
        assert!(!status.exists() && !record.exists(), "{case}");
        assert_eq!(mtime(&local), remote_t, "{case}");
        // Finished: SeedSync ends its claim, then the next case starts
        // from a new half file.
        seedsync_transfer::partial::release(&f.downloads(), "odd.bin").unwrap();
        std::fs::remove_file(&local).unwrap();
    }
}

/// The seedbox file changing during the download is caught before the
/// file is finished off; the next try fetches it again from the start.
#[tokio::test]
async fn file_changed_on_the_seedbox_mid_download_is_fetched_again() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    // Slow enough that 40 MB can't finish before the change below.
    proxy.set_latency(50);
    let t = SftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port))
        .start(&f.job("big.bin", false))
        .await
        .unwrap();
    let waiter = tokio::spawn(t.wait());
    wait_for_bytes(&f.downloads(), "big.bin", 512 * 1024).await;
    // Hold the download (it can't finish while each chunk takes a second)
    // so the change lands mid-download even on a fast machine.
    proxy.set_latency(1000);
    let mut c = SshClient::new(s.target());
    let p = seedsync_remote::ssh::shell_quote(&format!("{}/big.bin", f.remote_root));
    sh(&mut c, &format!("touch -d '2001-02-03 04:05:06' {p}")).await;
    assert!(!waiter.is_finished(), "finished before the change");
    c.close().await;
    proxy.set_latency(0);
    let err = waiter.await.unwrap().unwrap_err();
    assert_eq!(err.kind, K::Temporary, "{err}");
    assert!(err.message.contains("changed on the seedbox"), "{err}");

    SftpEngine::new(f.config(&s))
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches("big.bin");
    assert_eq!(
        mtime(&f.downloads().join("big.bin")),
        f.remote_mtime(&s, "big.bin").await
    );
}

#[tokio::test]
async fn either_engine_finishes_the_others_download() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(5);

    // Native starts, lftp finishes.
    let t = SftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port))
        .start(&f.job("big.bin", false))
        .await
        .unwrap();
    let stop = t.stop_handle();
    let waiter = tokio::spawn(t.wait());
    wait_for_bytes(&f.downloads(), "big.bin", 1024 * 1024).await;
    stop.stop();
    assert_eq!(waiter.await.unwrap().unwrap_err().kind, K::Stopped);
    f.lftp(&s)
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches("big.bin");

    // lftp starts (several connections), native finishes.
    std::fs::remove_file(f.downloads().join("big.bin")).unwrap();
    let mut slow = LftpConfig::new(
        "127.0.0.1",
        proxy.port,
        &s.user,
        LftpAuth::Password(Secret::new(&s.password)),
        f.local.path().join("known_hosts_proxy"),
    );
    slow.host_key = Some(f.host_key.clone());
    slow.net_timeout = Duration::from_secs(10);
    let t = LftpEngine::new(slow)
        .start(&f.job("big.bin", false))
        .await
        .unwrap();
    let stop = t.stop_handle();
    let waiter = tokio::spawn(t.wait());
    wait_for_bytes(&f.downloads(), "big.bin", 1024 * 1024).await;
    stop.stop();
    assert_eq!(waiter.await.unwrap().unwrap_err().kind, K::Stopped);
    SftpEngine::new(f.config(&s))
        .start(&f.job("big.bin", false))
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
    let engine = SftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port));
    let t = engine.start(&f.job("big.bin", false)).await.unwrap();
    let waiter = tokio::spawn(t.wait());
    wait_for_bytes(&f.downloads(), "big.bin", 512 * 1024).await;
    proxy.cut_all().await;
    proxy.set_latency(0);
    // Reconnects by itself and carries on from the same bytes.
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
    let err = SftpEngine::new(config)
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert_eq!(err.kind, K::Temporary, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "gave up too slowly"
    );
}

#[tokio::test]
async fn wrong_password_is_auth() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mut config = f.config(&s);
    config.target.auth = Auth::Password(Secret::new("definitely-wrong"));
    let started = Instant::now();
    let err = SftpEngine::new(config)
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert_eq!(err.kind, K::Auth, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "auth failure must not retry"
    );
}

#[tokio::test]
async fn missing_remote_file() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let engine = SftpEngine::new(f.config(&s));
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
    // A bad name is refused before connecting.
    let err = engine.start(&f.job("../etc", false)).await.unwrap_err();
    assert_eq!(err.kind, K::RemoteMissing, "{err}");
}

#[tokio::test]
async fn changed_host_key_is_refused() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mut config = f.config(&s);
    config.target.pinned_host_key = Some("SHA256:not-the-real-key".into());
    let err = SftpEngine::new(config)
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert_eq!(err.kind, K::HostKeyChanged, "{err}");
    assert!(!f.downloads().join("big.bin").exists(), "nothing written");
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
    config.target.auth = Auth::Keys(vec![key]);
    SftpEngine::new(config)
        .start(&f.job("odd.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    f.assert_matches("odd.bin");
}

#[tokio::test]
async fn disk_filling_up_mid_download() {
    let Some(s) = server() else { return };
    let Some(small) = std::env::var_os("SEEDSYNC_TEST_SMALL_DISK") else {
        eprintln!("skipping: SEEDSYNC_TEST_SMALL_DISK not set");
        return;
    };
    let f = fixture(&s).await;
    let target = tempfile::tempdir_in(small).unwrap();
    let mut job = f.job("big.bin", false);
    job.local_dir = target.path().to_owned();
    let err = tokio::time::timeout(
        Duration::from_secs(60),
        SftpEngine::new(f.config(&s))
            .start(&job)
            .await
            .unwrap()
            .wait(),
    )
    .await
    .expect("disk full was not detected")
    .unwrap_err();
    assert_eq!(err.kind, K::DiskFull, "{err}");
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
    let mut job = f.job("odd.bin", false);
    job.local_dir = ro;
    // Refused when the download claims its target, before anything runs,
    // or by the engine itself: either way a permission error.
    let err = match SftpEngine::new(f.config(&s)).start(&job).await {
        Ok(t) => t.wait().await.unwrap_err(),
        Err(e) => e,
    };
    assert_eq!(err.kind, K::LocalPermission, "{err}");
}

#[tokio::test]
async fn far_away_seedbox_is_still_fast() {
    // 20 ms each way (40 ms round trips, like a seedbox in another
    // country). One request at a time would manage about 6 MB/s (255 KiB
    // per round trip); pipelining over several connections must do far
    // better. lftp's speed on the same link is printed for comparison.
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_delay(20);
    let started = Instant::now();
    SftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port))
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let native = BIG_MB as f64 / started.elapsed().as_secs_f64();
    f.assert_matches("big.bin");
    std::fs::remove_file(f.downloads().join("big.bin")).unwrap();

    let mut c = LftpConfig::new(
        "127.0.0.1",
        proxy.port,
        &s.user,
        LftpAuth::Password(Secret::new(&s.password)),
        f.local.path().join("known_hosts_far"),
    );
    c.host_key = Some(f.host_key.clone());
    c.net_timeout = Duration::from_secs(20);
    let started = Instant::now();
    LftpEngine::new(c)
        .start(&f.job("big.bin", false))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let lftp = BIG_MB as f64 / started.elapsed().as_secs_f64();
    f.assert_matches("big.bin");
    eprintln!("40 ms round trips, 4 connections: native {native:.0} MB/s, lftp {lftp:.0} MB/s");
    // The bar is twice the one-request-at-a-time ceiling, not an absolute
    // speed: debug-build encryption on a shared CI runner tops out around
    // 20-30 MB/s, so a higher bar would measure the runner's CPU instead.
    assert!(
        native > 12.0,
        "native only {native:.1} MB/s; without pipelining it would be about 6"
    );
}

// ---------- interruptions, on both engines ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Eng {
    Lftp,
    Native,
}

impl Fixture {
    /// A job the way the supervisor builds it: sizes from the seedbox scan.
    fn real_job(&self, name: &str) -> TransferJob {
        let mut job = self.job(name, name == "Show S01");
        match name {
            "big.bin" => job.expected_size = Some(BIG_MB * 1024 * 1024),
            "odd.bin" => job.expected_size = Some(5_000_001),
            "Show S01" => {
                job.files = vec![
                    ("e01.mkv".into(), 300_000),
                    ("Sub/e02.mkv".into(), 3_000_000),
                    ("Sub/Deeper/e03.mkv".into(), 70_000),
                    ("empty".into(), 0),
                ]
            }
            _ => {}
        }
        job
    }

    fn lftp_via(&self, s: &Server, port: u16) -> LftpEngine {
        let mut c = LftpConfig::new(
            "127.0.0.1",
            port,
            &s.user,
            LftpAuth::Password(Secret::new(&s.password)),
            self.local.path().join(format!("known_hosts_{port}")),
        );
        c.host_key = Some(self.host_key.clone());
        c.net_timeout = Duration::from_secs(10);
        c.reconnect_base = Duration::from_secs(1);
        LftpEngine::new(c)
    }

    async fn run(
        &self,
        s: &Server,
        eng: Eng,
        port: Option<u16>,
        job: &TransferJob,
    ) -> Result<(), seedsync_transfer::TransferError> {
        match (eng, port) {
            (Eng::Lftp, None) => self.lftp(s).start(job).await?.wait().await,
            (Eng::Lftp, Some(p)) => self.lftp_via(s, p).start(job).await?.wait().await,
            (Eng::Native, None) => {
                SftpEngine::new(self.config(s))
                    .start(job)
                    .await?
                    .wait()
                    .await
            }
            (Eng::Native, Some(p)) => {
                SftpEngine::new(self.config_via(s, "127.0.0.1", p))
                    .start(job)
                    .await?
                    .wait()
                    .await
            }
        }
    }

    fn clear(&self, name: &str) {
        let target = self.downloads().join(name);
        let _ = std::fs::remove_dir_all(&target);
        let _ = std::fs::remove_file(&target);
        for leftover in std::fs::read_dir(self.downloads()).unwrap().flatten() {
            if leftover.file_name().to_string_lossy().starts_with(name) {
                let _ = std::fs::remove_file(leftover.path());
            }
        }
    }

    fn matches(&self, name: &str) -> bool {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.assert_matches(name))).is_ok()
    }
}

/// Every pairing of "engine that gets interrupted" and "engine that
/// finishes", stopped at many moments, several times per download, on
/// files and a folder. The content must match every time.
#[tokio::test]
async fn stopped_at_many_moments_on_either_engine_ends_identical() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    let mut bad = Vec::new();
    let mut round = 0u64;
    for (first, last) in [
        (Eng::Lftp, Eng::Lftp),
        (Eng::Lftp, Eng::Native),
        (Eng::Native, Eng::Lftp),
        (Eng::Native, Eng::Native),
    ] {
        for name in ["big.bin", "Show S01", "odd.bin"] {
            round += 1;
            f.clear(name);
            proxy.set_latency(10 + round % 3 * 10);
            let job = f.real_job(name);
            for (i, ms) in [0u64, 20, 150, 500, 1200].iter().enumerate() {
                let ms = ms + round * 13 + i as u64 * 7;
                let stop;
                let waiter = match first {
                    Eng::Lftp => {
                        let t = f.lftp_via(&s, proxy.port).start(&job).await.unwrap();
                        stop = t.stop_handle();
                        tokio::spawn(t.wait())
                    }
                    Eng::Native => {
                        let t = SftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port))
                            .start(&job)
                            .await
                            .unwrap();
                        stop = t.stop_handle();
                        tokio::spawn(t.wait())
                    }
                };
                tokio::time::sleep(Duration::from_millis(ms)).await;
                stop.stop();
                let _ = waiter.await.unwrap();
            }
            f.run(&s, last, None, &job).await.unwrap();
            if !f.matches(name) {
                bad.push((first, last, name));
            }
        }
    }
    assert!(bad.is_empty(), "wrong content: {bad:?}");
}

/// Dropped links mid-download on both engines: the engine must either
/// finish with the right content or fail, never finish wrong.
#[tokio::test]
async fn dropped_links_never_leave_a_wrong_file() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(10);
    let mut bad = Vec::new();
    for eng in [Eng::Lftp, Eng::Native] {
        for (i, name) in ["big.bin", "Show S01"].into_iter().enumerate() {
            f.clear(name);
            let job = f.real_job(name);
            let cutter = {
                let proxy = &proxy;
                async move {
                    for k in 0..3u64 {
                        tokio::time::sleep(Duration::from_millis(300 + 200 * k + 50 * i as u64))
                            .await;
                        proxy.cut_all().await;
                    }
                }
            };
            let (result, ()) = tokio::join!(f.run(&s, eng, Some(proxy.port), &job), cutter);
            if result.is_err() {
                f.run(&s, eng, None, &job).await.unwrap();
            }
            if !f.matches(name) {
                bad.push((eng, name, result.is_ok()));
            }
        }
    }
    assert!(bad.is_empty(), "wrong content: {bad:?}");
}

/// Run by `killed_hard_on_either_engine_ends_identical` in a child
/// process, which the parent SIGKILLs mid-download.
#[tokio::test]
async fn child_download_until_killed() {
    let (Ok(remote), Ok(local), Ok(name), Ok(eng), Ok(port)) = (
        std::env::var("SEEDSYNC_CHILD_REMOTE"),
        std::env::var("SEEDSYNC_CHILD_LOCAL"),
        std::env::var("SEEDSYNC_CHILD_NAME"),
        std::env::var("SEEDSYNC_CHILD_ENGINE"),
        std::env::var("SEEDSYNC_CHILD_PORT"),
    ) else {
        return;
    };
    let Some(s) = server() else { return };
    let port: u16 = port.parse().unwrap();
    let job: TransferJob = TransferJob {
        name: name.clone(),
        is_dir: name == "Show S01",
        remote_dir: remote,
        local_dir: PathBuf::from(&local),
        expected_size: None,
        connections_per_file: 4,
        parallel_files: 2,
        connection_limit: 0,
        use_temp_file: false,
        files: Vec::new(),
    };
    if eng == "lftp" {
        let mut c = LftpConfig::new(
            "127.0.0.1",
            port,
            &s.user,
            LftpAuth::Password(Secret::new(&s.password)),
            PathBuf::from(&local).join("../known_hosts_child"),
        );
        c.host_key = std::env::var("SEEDSYNC_CHILD_HOSTKEY").ok();
        let _ = LftpEngine::new(c).start(&job).await.unwrap().wait().await;
    } else {
        let c = SftpConfig::new(s.target_via("127.0.0.1", port));
        let _ = SftpEngine::new(c).start(&job).await.unwrap().wait().await;
    }
}

/// SIGKILLs the whole app (and lftp with it, as `docker kill` would) at
/// many moments, then finishes with each engine and compares SHA-256.
#[tokio::test]
async fn killed_hard_on_either_engine_ends_identical() {
    let Some(s) = server() else { return };
    if std::env::var("SEEDSYNC_CHILD_NAME").is_ok() {
        return;
    }
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    let mut bad = Vec::new();
    let mut partials = 0;
    let mut round = 0u64;
    for (first, last) in [
        (Eng::Lftp, Eng::Lftp),
        (Eng::Lftp, Eng::Native),
        (Eng::Native, Eng::Lftp),
        (Eng::Native, Eng::Native),
    ] {
        for name in ["big.bin", "Show S01"] {
            round += 1;
            f.clear(name);
            proxy.set_latency(10 + round % 3 * 10);
            for (i, ms) in [60u64, 250, 600, 1100].iter().enumerate() {
                let ms = ms + round * 17 + i as u64 * 5;
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["child_download_until_killed", "--exact", "--test-threads=1"])
                    .env("SEEDSYNC_CHILD_REMOTE", &f.remote_root)
                    .env("SEEDSYNC_CHILD_LOCAL", f.downloads())
                    .env("SEEDSYNC_CHILD_NAME", name)
                    .env(
                        "SEEDSYNC_CHILD_ENGINE",
                        if first == Eng::Lftp { "lftp" } else { "native" },
                    )
                    .env("SEEDSYNC_CHILD_PORT", proxy.port.to_string())
                    .env("SEEDSYNC_CHILD_HOSTKEY", &f.host_key)
                    .process_group(0)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(ms)).await;
                // The whole group, lftp included.
                // lftp runs in its own process group; a container kill
                // takes it too, so kill every group under the child.
                let mut groups = vec![child.id() as i32];
                groups.extend(descendants(child.id()).into_iter().map(|p| p as i32));
                for g in groups {
                    kill_group(g);
                }
                child.wait().unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                let on_disk = std::fs::read_dir(f.downloads())
                    .unwrap()
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with(name));
                partials += usize::from(on_disk);
            }
            f.run(&s, last, None, &f.real_job(name)).await.unwrap();
            if !f.matches(name) {
                bad.push((first, last, name));
            }
        }
    }
    eprintln!("kills that left something on disk: {partials} of 32");
    assert!(bad.is_empty(), "wrong content after SIGKILL: {bad:?}");
    // The earliest kills land before anything is written.
    assert!(partials >= 12, "the kills must land mid-download");
}

/// Kills a process group; it may already be gone.
fn kill_group(pgid: i32) {
    let _ = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{pgid}")])
        .stderr(std::process::Stdio::null())
        .status();
}

/// Every process below `pid`, from /proc.
fn descendants(pid: u32) -> Vec<u32> {
    let mut parents = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(p) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        // "pid (comm) state ppid ...": comm may hold spaces.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        if let Some(ppid) = rest
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<u32>().ok())
        {
            parents.push((p, ppid));
        }
    }
    let mut out = Vec::new();
    let mut todo = vec![pid];
    while let Some(p) = todo.pop() {
        for (c, pp) in &parents {
            if *pp == p {
                out.push(*c);
                todo.push(*c);
            }
        }
    }
    out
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
    let err = SftpEngine::new(f.config(&s))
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

/// The checks before and after a file (is this partial really that file, did
/// the seedbox copy change) connect too, and must count towards the limit.
#[tokio::test(flavor = "multi_thread")]
async fn connection_limit_holds_for_checks_too() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mut c = SshClient::new(s.target());
    let q = seedsync_remote::ssh::shell_quote(&f.remote_root);
    sh(
        &mut c,
        &format!(
            "cd {q} && mkdir many && for i in 1 2 3 4 5 6 7 8; do \
             head -c 3000000 /dev/urandom > many/$i.bin; done"
        ),
    )
    .await;
    c.close().await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(5);
    let mut job = f.job("many", true);
    job.connections_per_file = 3;
    job.parallel_files = 4;
    job.connection_limit = 3;
    SftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port))
        .start(&job)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(
        proxy.peak_connections() <= 3,
        "{} connections open with a limit of 3",
        proxy.peak_connections()
    );
}

/// Not run by default: how each engine scales with connections. Run with
/// `--ignored --nocapture connection_scaling`. By default the link caps
/// every connection (as many seedboxes do); SEEDSYNC_SCALING_DIRECT=1 uses
/// the server directly (add delay with `tc qdisc add dev lo root netem
/// delay 20ms` for a far-away seedbox). SEEDSYNC_SCALING_MB sets the file
/// size (default 200).
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn connection_scaling() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let mb: u64 = std::env::var("SEEDSYNC_SCALING_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    let mut c = SshClient::new(s.target());
    let q = seedsync_remote::ssh::shell_quote(&f.remote_root);
    sh(
        &mut c,
        &format!("cd {q} && head -c {} /dev/urandom > huge.bin", mb << 20),
    )
    .await;
    let out = c
        .exec(&format!("cd {q} && sha256sum < huge.bin"), T)
        .await
        .unwrap();
    let want = String::from_utf8_lossy(&out.stdout)[..64].to_owned();
    c.close().await;
    let direct = std::env::var_os("SEEDSYNC_SCALING_DIRECT").is_some();
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    match std::env::var("SEEDSYNC_SCALING_DELAY")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(ms) => proxy.set_delay(ms),
        None => proxy.set_latency(4),
    }
    let port = (!direct).then_some(proxy.port);
    for n in [1u32, 4, 8, 16] {
        for eng in [Eng::Lftp, Eng::Native] {
            f.clear("huge.bin");
            let mut job = f.job("huge.bin", false);
            job.expected_size = Some(mb << 20);
            job.connections_per_file = n;
            let started = Instant::now();
            f.run(&s, eng, port, &job).await.unwrap();
            let mbs = mb as f64 / started.elapsed().as_secs_f64();
            eprintln!("{n:>2} connections  {eng:?}  {mbs:.1} MB/s");
            assert_eq!(sha256(&f.downloads().join("huge.bin")), want);
        }
    }
}

/// dot's review: neither engine ever writes into, cuts back or deletes
/// something in the download folder that it didn't start: a file or folder
/// of the same name that was already there, even one that looks like an
/// unfinished download with gaps. The supervisor downloads beside it
/// instead.
#[tokio::test]
async fn something_already_here_is_never_touched_by_either_engine() {
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    for eng in [Eng::Lftp, Eng::Native] {
        // A short file with a hole in it and no download record: exactly
        // what the gap fix cuts back when it is SeedSync's own.
        f.clear("big.bin");
        let path = f.downloads().join("big.bin");
        {
            use std::os::unix::fs::FileExt;
            let file = std::fs::File::create(&path).unwrap();
            file.write_all_at(&[7u8; 300_000], 0).unwrap();
            file.write_all_at(&[9u8; 1000], 4 * 1024 * 1024).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        let err = f
            .run(&s, eng, None, &f.real_job("big.bin"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, K::LocalExists, "{eng:?}: {err}");
        assert_eq!(std::fs::read(&path).unwrap(), before, "{eng:?} changed it");
        assert!(!seedsync_transfer::partial::owns(
            &f.downloads(),
            "big.bin",
            false
        ));

        // A folder with something of the user's in it.
        f.clear("Show S01");
        let dir = f.downloads().join("Show S01");
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        std::fs::write(dir.join("Sub/e02.mkv"), b"mine").unwrap();
        let err = f
            .run(&s, eng, None, &f.real_job("Show S01"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, K::LocalExists, "{eng:?}: {err}");
        assert_eq!(std::fs::read(dir.join("Sub/e02.mkv")).unwrap(), b"mine");
        assert!(!dir.join("e01.mkv").exists(), "{eng:?} wrote into it");
    }
    f.clear("big.bin");
    f.clear("Show S01");
}

/// dot's fifth review: in the download folder, a file that is only
/// probably SeedSync's is never written to by either engine, also when its
/// bytes don't match the seedbox (the native engine would start it over and
/// cut it to zero). Three ways to be "probably": lftp's records from before
/// claims, claimed but never named (a hard kill), and named under other
/// numbers but with the same content (the Unraid mover). Every byte, the
/// date and the records stay; the supervisor continues a copy instead.
#[tokio::test]
async fn a_probably_own_file_elsewhere_is_never_written_to() {
    use seedsync_transfer::partial;
    use std::os::unix::fs::MetadataExt;
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let here = f.local.path().join("downloads");
    let size = 5_000_001u64;
    let half = size / 2;
    for eng in [Eng::Native, Eng::Lftp] {
        for how in [
            "lftp's record",
            "claimed, never named",
            "moved by the mover",
        ] {
            let _ = std::fs::remove_dir_all(&here);
            std::fs::create_dir(&here).unwrap();
            let path = here.join("odd.bin");
            let status = partial::status_path(&path);
            // Half a file of the right length but the wrong bytes.
            std::fs::write(&path, vec![0xAB; half as usize]).unwrap();
            std::fs::write(
                &status,
                format!("size={size}\n0.pos={half}\n0.limit={size}\n"),
            )
            .unwrap();
            match how {
                "claimed, never named" => {
                    std::fs::remove_file(&path).unwrap();
                    partial::claim(&here, "odd.bin").unwrap();
                    std::fs::write(&path, vec![0xAB; half as usize]).unwrap();
                }
                "moved by the mover" => {
                    std::fs::remove_file(&path).unwrap();
                    partial::claim(&here, "odd.bin").unwrap();
                    std::fs::write(&path, vec![0xAB; half as usize]).unwrap();
                    partial::stamp(&here, "odd.bin").unwrap();
                    // A new inode, same bytes and date.
                    let t = std::fs::metadata(&path).unwrap().modified().unwrap();
                    let tmp = here.join("moving");
                    std::fs::copy(&path, &tmp).unwrap();
                    std::fs::File::options()
                        .write(true)
                        .open(&tmp)
                        .unwrap()
                        .set_modified(t)
                        .unwrap();
                    std::fs::rename(&tmp, &path).unwrap();
                }
                _ => {}
            }
            assert_eq!(
                partial::ownership(&here, "odd.bin", false),
                partial::Ownership::Adopted,
                "{how}"
            );
            let before = std::fs::read(&path).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let status_before = std::fs::read(&status).unwrap();
            let mut job = f.real_job("odd.bin");
            job.local_dir = here.clone();
            let err = f.run(&s, eng, None, &job).await.unwrap_err();
            assert_eq!(err.kind, K::LocalExists, "{eng:?} {how}: {err}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{eng:?} {how}");
            let after = std::fs::metadata(&path).unwrap();
            assert_eq!(
                (after.ino(), after.mtime(), after.mtime_nsec(), after.len()),
                (meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.len()),
                "{eng:?} {how}"
            );
            assert_eq!(
                std::fs::read(&status).unwrap(),
                status_before,
                "{eng:?} {how}"
            );
            assert_eq!(
                partial::ownership(&here, "odd.bin", false),
                partial::Ownership::Adopted,
                "{eng:?} {how}: still only probably SeedSync's"
            );
        }
    }
}

/// The coordinator's question: on an Unraid user share (FUSE) the device
/// and inode numbers can change with a remount or the mover. A download
/// stopped half way is still SeedSync's afterwards and is resumed, not
/// fetched again beside it; and a finished copy's check record (its files'
/// sizes and dates) still fits after another remount and a move, so it
/// doesn't turn "Not checked". Needs bindfs and root or passwordless sudo:
/// set SEEDSYNC_TEST_FUSE=1 (CI does).
#[tokio::test]
async fn a_download_on_a_remounted_fuse_share_is_resumed() {
    if std::env::var_os("SEEDSYNC_TEST_FUSE").is_none() {
        return;
    }
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let under = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root = rustix::process::getuid().is_root();
    let run = |cmd: &[&str]| {
        let mut c = if root {
            std::process::Command::new(cmd[0])
        } else {
            let mut c = std::process::Command::new("sudo");
            c.arg("-n").arg(cmd[0]);
            c
        };
        let st = c.args(&cmd[1..]).status().unwrap();
        assert!(st.success(), "{cmd:?}");
    };
    let dl = f.downloads();
    let (u, d, sc) = (
        under.path().to_str().unwrap().to_owned(),
        dl.to_str().unwrap().to_owned(),
        scratch.path().to_str().unwrap().to_owned(),
    );
    let mount = || run(&["bindfs", "-o", "allow_other", &u, &d]);
    // Remounted after another mount appeared: a new device number.
    let remount = || {
        run(&["umount", &d]);
        run(&["mount", "-t", "tmpfs", "none", &sc]);
        mount();
    };
    let unmount_all = || {
        let _ = std::process::Command::new(if root { "umount" } else { "sudo" })
            .args(if root {
                vec![d.as_str()]
            } else {
                vec!["-n", "umount", d.as_str()]
            })
            .status();
        let _ = std::process::Command::new(if root { "umount" } else { "sudo" })
            .args(if root {
                vec![sc.as_str()]
            } else {
                vec!["-n", "umount", sc.as_str()]
            })
            .status();
    };
    mount();
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(30);
    let job = f.real_job("big.bin");
    let t = SftpEngine::new(f.config_via(&s, "127.0.0.1", proxy.port))
        .start(&job)
        .await
        .unwrap();
    let stop = t.stop_handle();
    let waiter = tokio::spawn(t.wait());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    stop.stop();
    let _ = waiter.await.unwrap();
    // What the supervisor does when an engine run ends.
    seedsync_transfer::partial::stamp(&dl, "big.bin").unwrap();
    let dev = |p: &Path| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p).unwrap().dev()
    };
    let before = dev(&dl.join("big.bin"));
    remount();
    let after = dev(&dl.join("big.bin"));
    let done = match SftpEngine::new(f.config(&s)).start(&job).await {
        Ok(t) => t.wait().await,
        Err(e) => Err(e),
    };
    let records = done.is_ok().then(|| {
        f.assert_matches("big.bin");
        // The check record's view of the local copy, before and after
        // another remount and a move like the mover's (a copy keeping the
        // date, then the old file removed).
        let remote = seedsync_core::ScannedFile::file("big.bin", BIG_MB * 1024 * 1024, Some(1));
        let fp = || {
            let l = seedsync_remote::LocalScanner::new(&dl, false)
                .scan_single("big.bin")
                .unwrap();
            seedsync_core::model::local_fingerprint(&remote, l.as_ref())
        };
        let first = fp();
        // The mover works on the disks under the share, not through it.
        run(&["umount", &d]);
        let target = under.path().join("big.bin");
        let moved = under.path().join("big.bin.moving");
        let t = std::fs::metadata(&target).unwrap().modified().unwrap();
        std::fs::copy(&target, &moved).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&moved)
            .unwrap()
            .set_modified(t)
            .unwrap();
        std::fs::rename(&moved, &target).unwrap();
        run(&["mount", "-t", "tmpfs", "none", &sc]);
        mount();
        (first, fp())
    });
    unmount_all();
    assert_ne!(before, after, "the remount should change the device number");
    done.expect("the half download is SeedSync's after the remount");
    let (first, again) = records.unwrap();
    assert_eq!(first, again, "the check record no longer fits");
}

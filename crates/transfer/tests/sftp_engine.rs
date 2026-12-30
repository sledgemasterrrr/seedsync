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
    std::fs::create_dir(local.path().join("downloads")).unwrap();
    Fixture {
        remote_root: remote.path.clone(),
        _remote: remote,
        local,
        host_key: s.public_key().await,
        sums,
    }
}

impl Fixture {
    fn downloads(&self) -> PathBuf {
        self.local.path().join("downloads")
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
    // Leaves nothing but the files.
    let mut left: Vec<_> = std::fs::read_dir(f.downloads())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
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
    let err = SftpEngine::new(f.config(&s))
        .start(&job)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert_eq!(err.kind, K::LocalPermission, "{err}");
}

#[tokio::test]
async fn far_away_seedbox_is_still_fast() {
    // 50 ms each way (100 ms round trips, like a seedbox on another
    // continent). Asking for many pieces ahead must be far faster than
    // asking for one at a time. Both are timed here, on the same machine
    // under the same load, because an absolute speed would measure the
    // debug build's encryption: Rust 1.101 alone made that a third slower.
    // lftp's speed on the same link is printed for comparison.
    let Some(s) = server() else { return };
    let f = fixture(&s).await;
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_delay(50);
    let mut speeds = Vec::new();
    let normal = f.config_via(&s, "127.0.0.1", proxy.port).reads_in_flight;
    for reads_in_flight in [1, normal] {
        let mut c = f.config_via(&s, "127.0.0.1", proxy.port);
        c.reads_in_flight = reads_in_flight;
        let started = Instant::now();
        SftpEngine::new(c)
            .start(&f.job("big.bin", false))
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        speeds.push(BIG_MB as f64 / started.elapsed().as_secs_f64());
        f.assert_matches("big.bin");
        std::fs::remove_file(f.downloads().join("big.bin")).unwrap();
    }
    let (one_at_a_time, native) = (speeds[0], speeds[1]);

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
    eprintln!(
        "100 ms round trips, 4 connections: native {native:.1} MB/s, \
         {one_at_a_time:.1} MB/s with one request at a time, lftp {lftp:.1} MB/s"
    );
    // About 2 times as fast even on two busy CPUs, and the same speed if
    // asking ahead is broken.
    assert!(
        native > one_at_a_time * 1.3,
        "native only {native:.1} MB/s, against {one_at_a_time:.1} MB/s with one request at a time"
    );
}

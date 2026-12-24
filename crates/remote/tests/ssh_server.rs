//! Integration tests against a real OpenSSH server.
//!
//! The server settings and the fault-injecting proxy come from
//! `seedsync-test-support`; see its docs for the environment variables.

// Test helpers outside `#[test]` functions: panicking on failure is the point.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use seedsync_core::{Backoff, ScannedFile, Secret};
use seedsync_remote::{Auth, ErrorClass, ListMode, RemoteError, RemoteScanner, SshClient};
use seedsync_test_support::{FaultProxy, RemoteDir, T, server, sh};
use std::time::Duration;
use tokio::net::TcpListener;

/// Creates a tree with awkward names, a partial-download status file and a
/// folder symlink loop.
async fn make_fixture(client: &mut SshClient, root: &str) {
    let q = seedsync_remote::ssh::shell_quote(root);
    sh(
        client,
        &format!(
            "cd {q} && mkdir -p 'Show S01/Sub' Empty \"it's\" && \
             head -c 1000 /dev/zero > 'Show S01/e01.mkv' && \
             head -c 234 /dev/zero > 'Show S01/Sub/e02.mkv' && \
             head -c 5 /dev/zero > \"it's/quote.txt\" && \
             head -c 77 /dev/zero > 'top.bin' && \
             printf 'size=1\\n' > 'top.bin.lftp-pget-status' && \
             head -c 3 /dev/zero > \"$(printf 'tab\\there')\" && \
             ln -s ../'Show S01' 'Show S01/Sub/loop'"
        ),
    )
    .await;
}

fn expected_top(files: &[ScannedFile]) {
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["Empty", "Show S01", "it's", "tab\there", "top.bin"]);
    let show = &files[1];
    assert!(show.is_dir);
    assert_eq!(show.size, 1234, "loop must not be counted");
    assert_eq!(show.find("Sub/e02.mkv").unwrap().size, 234);
    assert_eq!(files[0].size, 0);
    assert_eq!(files[2].find("quote.txt").unwrap().size, 5);
    assert_eq!(files[4].size, 77, "remote size is the real size");
    assert!(files.iter().all(|f| f.modified.is_some()));
}

#[tokio::test]
async fn password_login_and_host_key_pinning() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let out = c
        .exec("echo hello; echo oops >&2; exit 7", T)
        .await
        .unwrap();
    assert_eq!(out.stdout, b"hello\n");
    assert_eq!(out.stderr_text(), "oops");
    assert_eq!(out.exit_status, Some(7));
    let fp = c.host_key_fingerprint().unwrap();
    assert!(fp.starts_with("SHA256:"), "{fp}");
    c.close().await;

    // The same key pinned: fine.
    let mut t = s.target();
    t.pinned_host_key = Some(fp);
    let mut c = SshClient::new(t.clone());
    assert!(c.exec("true", T).await.unwrap().success());
    c.close().await;

    // A different pinned key: refused, never retried.
    t.pinned_host_key = Some("SHA256:not-the-real-key".into());
    let err = SshClient::new(t).exec("true", T).await.unwrap_err();
    assert_eq!(err.class(), ErrorClass::HostKeyChanged, "{err}");
}

#[tokio::test]
async fn wrong_password_is_an_auth_error() {
    let Some(s) = server() else { return };
    let mut t = s.target();
    t.auth = Auth::Password(Secret::new("definitely-wrong"));
    let err = SshClient::new(t).exec("true", T).await.unwrap_err();
    assert!(matches!(err, RemoteError::AuthFailed { .. }), "{err}");
    assert_eq!(err.class(), ErrorClass::Auth);
}

#[tokio::test]
async fn nothing_listening_is_temporary() {
    let Some(s) = server() else { return };
    // Bind then drop to get a port with nothing on it.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let err = SshClient::new(s.target_via("127.0.0.1", port))
        .exec("true", T)
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Temporary, "{err}");
}

#[tokio::test]
async fn key_login() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let key =
        russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
    let public = key.public_key().to_openssh().unwrap();
    sh(
        &mut c,
        &format!(
            "mkdir -p ~/.ssh && chmod 700 ~/.ssh && echo {} >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys",
            seedsync_remote::ssh::shell_quote(&public)
        ),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("id_ed25519");
    std::fs::write(
        &path,
        key.to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap()
            .as_bytes(),
    )
    .unwrap();

    let mut t = s.target();
    t.auth = Auth::Keys(vec![dir.path().join("missing"), path]);
    let mut kc = SshClient::new(t.clone());
    let out = kc.exec("echo key-ok", T).await.unwrap();
    assert_eq!(out.stdout, b"key-ok\n");

    // No key files at all: a config error, not an endless retry.
    t.auth = Auth::Keys(vec![dir.path().join("missing")]);
    let err = SshClient::new(t).exec("true", T).await.unwrap_err();
    assert_eq!(err.class(), ErrorClass::Config, "{err}");
}

#[tokio::test]
async fn scan_matches_in_both_listing_modes() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut c).await;
    make_fixture(&mut c, &dir.path).await;

    let mut auto = RemoteScanner::new(c, &dir.path);
    let scan = auto.scan().await.unwrap();
    assert_eq!(auto.mode(), Some(ListMode::GnuFind));
    expected_top(&scan.files);
    // The loop is reported, not followed.
    assert!(!scan.warnings.is_empty());

    let mut fallback =
        RemoteScanner::new(SshClient::new(s.target()), &dir.path).with_mode(ListMode::FindStat);
    let scan2 = fallback.scan().await.unwrap();
    expected_top(&scan2.files);
}

/// A clean listing is complete; one that skipped an unreadable folder still
/// lists what it could but says it is partial.
#[tokio::test]
async fn unreadable_folder_makes_the_listing_partial() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut c).await;
    let q = seedsync_remote::ssh::shell_quote(&dir.path);
    sh(
        &mut c,
        &format!("cd {q} && mkdir -p a/inner b && head -c 9 /dev/zero > b/f"),
    )
    .await;
    let mut scanner = RemoteScanner::new(SshClient::new(s.target()), &dir.path);
    let scan = scanner.scan().await.unwrap();
    assert!(scan.complete, "{:?}", scan.warnings);
    assert!(scan.warnings.is_empty());

    sh(&mut c, &format!("chmod 000 {q}/a")).await;
    let scan = scanner.scan().await.unwrap();
    sh(&mut c, &format!("chmod 755 {q}/a")).await;
    let names: Vec<&str> = scan.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert!(!scan.complete);
    assert!(!scan.warnings.is_empty());
}

#[tokio::test]
async fn missing_remote_folder_is_a_config_error() {
    let Some(s) = server() else { return };
    let mut scanner = RemoteScanner::new(SshClient::new(s.target()), "/no/such/folder/here");
    let err = scanner.scan().await.unwrap_err();
    assert!(matches!(err, RemoteError::RemotePathMissing(_)), "{err}");
    assert_eq!(err.class(), ErrorClass::Config);
}

#[tokio::test]
async fn command_timeout_then_recovers() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let err = c
        .exec("sleep 10", Duration::from_millis(500))
        .await
        .unwrap_err();
    assert!(matches!(err, RemoteError::CommandTimeout { .. }), "{err}");
    assert!(err.is_temporary());
    assert!(c.exec("true", T).await.unwrap().success());
    assert_eq!(c.connect_count(), 2, "a timed-out link is replaced");
}

#[tokio::test]
async fn reconnects_after_the_link_is_cut() {
    let Some(s) = server() else { return };
    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    let mut c = SshClient::new(s.target_via("127.0.0.1", proxy.port));
    assert!(c.exec("true", T).await.unwrap().success());
    proxy.cut_all().await;
    // The first call after the cut may fail as temporary; the next one must
    // reconnect and work.
    if let Err(e) = c.exec("true", T).await {
        assert!(e.is_temporary(), "{e}");
    }
    let out = c.exec("echo back", T).await.unwrap();
    assert_eq!(out.stdout, b"back\n");
    assert!(c.connect_count() >= 2);
}

#[tokio::test]
async fn scan_survives_a_seedbox_outage() {
    let Some(s) = server() else { return };
    let mut setup = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut setup).await;
    make_fixture(&mut setup, &dir.path).await;

    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    let mut scanner = RemoteScanner::new(
        SshClient::new(s.target_via("127.0.0.1", proxy.port)),
        &dir.path,
    );
    expected_top(&scanner.scan().await.unwrap().files);

    // The seedbox "reboots": every link drops and new ones are refused for
    // a few seconds.
    proxy.cut_all().await;
    let restore = proxy.refuse_for(Duration::from_secs(3));
    let fast = Backoff {
        initial: Duration::from_millis(300),
        max: Duration::from_secs(1),
        ..Backoff::default()
    };
    let scan = scanner.scan_with_retry(fast, 30).await.unwrap();
    expected_top(&scan.files);
    restore.await.unwrap();
    assert!(scanner.client().connect_count() >= 2);
}

#[tokio::test]
async fn scan_works_over_a_slow_link() {
    let Some(s) = server() else { return };
    let mut setup = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut setup).await;
    make_fixture(&mut setup, &dir.path).await;

    let proxy = FaultProxy::start((s.host.clone(), s.port)).await;
    proxy.set_latency(150);
    let mut scanner = RemoteScanner::new(
        SshClient::new(s.target_via("127.0.0.1", proxy.port)),
        &dir.path,
    );
    expected_top(&scanner.scan().await.unwrap().files);
}

#[tokio::test]
async fn retry_gives_up_fast_on_errors_retrying_cannot_fix() {
    let Some(s) = server() else { return };
    let mut t = s.target();
    t.auth = Auth::Password(Secret::new("wrong"));
    let mut scanner = RemoteScanner::new(SshClient::new(t), "/tmp");
    let started = std::time::Instant::now();
    let err = scanner
        .scan_with_retry(Backoff::default(), 10)
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Auth);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "must not back off on auth errors"
    );
}

/// dot's third review: a seedbox delete removes only the files that were
/// checked, then the folders they leave empty; a file that appeared since
/// (and its folder) stays.
#[tokio::test]
async fn delete_files_removes_only_the_listed_files() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut c).await;
    let p = seedsync_remote::ssh::shell_quote(&dir.path);
    sh(
        &mut c,
        &format!(
            "cd {p} && mkdir -p 'Show S01/Sub' 'Show S01/Deep/er' 'Show S01/New' && echo a > 'Show S01/e1.mkv' \
             && echo b > \"Show S01/Sub/it's -rf.mkv\" && echo c > 'Show S01/Deep/er/e3' \
             && echo d > 'Show S01/New/late.mkv' && echo e > one.mkv"
        ),
    )
    .await;
    let mut scanner = RemoteScanner::new(c, &dir.path);
    scanner
        .delete_files(
            "Show S01",
            &[
                "Show S01/e1.mkv".into(),
                "Show S01/Sub/it's -rf.mkv".into(),
                "Show S01/Deep/er/e3".into(),
            ],
        )
        .await
        .unwrap();
    scanner
        .delete_files("one.mkv", &["one.mkv".into()])
        .await
        .unwrap();
    for (name, bad) in [
        ("Show S01", "Show S01/../one.mkv"),
        ("Show S01", "other/x"),
        ("Show S01", "Show S01x/y"),
        ("..", "../x"),
        ("Show S01", "Show S01//x"),
    ] {
        let err = scanner.delete_files(name, &[bad.into()]).await.unwrap_err();
        assert!(err.to_string().contains("refused"), "{bad:?}: {err}");
    }
    let files = scanner.scan().await.unwrap().files;
    assert_eq!(files.len(), 1, "{files:?}");
    let show = &files[0];
    assert_eq!(show.name, "Show S01");
    let names: Vec<&str> = show.children.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["New"], "{show:?}");
    assert_eq!(show.children[0].children[0].name, "late.mkv");
}

#[tokio::test]
async fn delete_entry_removes_only_the_named_item() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut c).await;
    let p = seedsync_remote::ssh::shell_quote(&dir.path);
    sh(
        &mut c,
        &format!(
            "cd {p} && mkdir -p 'Show S01/Sub' keep && echo x > 'Show S01/Sub/e1.mkv' \
             && echo y > \"it's -rf.txt\" && echo z > keep/k.txt && echo w > ../outside-{n}.txt",
            n = dir.path.rsplit('/').next().unwrap()
        ),
    )
    .await;
    let mut scanner = RemoteScanner::new(c, &dir.path);
    scanner.delete_entry("Show S01").await.unwrap();
    scanner.delete_entry("it's -rf.txt").await.unwrap();
    // Missing already: rm -rf is fine with that.
    scanner.delete_entry("not-there").await.unwrap();
    for bad in ["..", ".", "", "keep/k.txt", "../outside"] {
        let err = scanner.delete_entry(bad).await.unwrap_err();
        assert!(err.to_string().contains("refused"), "{bad:?}: {err}");
    }
    let names: Vec<String> = scanner
        .scan()
        .await
        .unwrap()
        .files
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert_eq!(names, ["keep"]);
    let outside = format!(
        "{}/../outside-{}.txt",
        dir.path,
        dir.path.rsplit('/').next().unwrap()
    );
    let out = scanner
        .client()
        .exec(
            &format!(
                "cat {} && rm -f {0}",
                seedsync_remote::ssh::shell_quote(&outside)
            ),
            T,
        )
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "w");

    let mut missing = RemoteScanner::new(SshClient::new(s.target()), "/no/such/folder/here");
    let err = missing.delete_entry("x").await.unwrap_err();
    assert!(matches!(err, RemoteError::RemotePathMissing(_)), "{err}");
}

#[tokio::test]
async fn digest_reads_the_seedbox_copy_with_odd_names() {
    let Some(s) = server() else { return };
    let mut c = SshClient::new(s.target());
    let dir = RemoteDir::new(&mut c).await;
    let p = seedsync_remote::ssh::shell_quote(&dir.path);
    sh(
        &mut c,
        &format!("cd {p} && mkdir -p \"it's\" && printf abc > \"it's/-n x.bin\""),
    )
    .await;
    let mut scanner = RemoteScanner::new(c, &dir.path);
    let d = scanner
        .digest("it's/-n x.bin", Duration::from_secs(30))
        .await
        .unwrap();
    assert!(d.steady());
    assert_eq!(d.before.unwrap().0, 3);
    assert!(d.before.unwrap().1.is_some());
    let hex: String = d
        .sha256
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        hex,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let gone = scanner
        .digest("it's/gone", Duration::from_secs(30))
        .await
        .unwrap();
    assert!(gone.before.is_none() && gone.sha256.is_none() && !gone.steady());
    for bad in ["../x", "/etc/passwd", "", "a//b", "./a"] {
        assert!(
            scanner.digest(bad, Duration::from_secs(5)).await.is_err(),
            "{bad:?}"
        );
    }
}

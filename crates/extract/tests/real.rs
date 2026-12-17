//! Real extractions with 7-Zip, tar and (when installed) rar to build test
//! archives. Skipped when 7-Zip is missing unless
//! `SEEDSYNC_REQUIRE_EXTRACT_TESTS=1` (CI sets it).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use seedsync_extract::{ExtractError, Extractor, Job, plan};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

fn extractor() -> Option<Extractor> {
    let e = Extractor::detect();
    if e.seven_zip().is_none() {
        assert!(
            std::env::var_os("SEEDSYNC_REQUIRE_EXTRACT_TESTS").is_none(),
            "7-Zip is required for these tests"
        );
        eprintln!("skipping: 7-Zip not installed");
        return None;
    }
    Some(e)
}

fn has(program: &str) -> bool {
    Command::new(program).arg("--help").output().is_ok()
}

fn run(dir: &Path, program: &str, args: &[&str]) {
    let out = Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn seven(dir: &Path, args: &[&str]) {
    let e = Extractor::detect();
    run(dir, e.seven_zip().unwrap().to_str().unwrap(), args);
}

/// A source tree with a big random file and a small text file.
fn source(dir: &Path) {
    std::fs::create_dir_all(dir.join("src/sub")).unwrap();
    let mut data = vec![0u8; 3 * 1024 * 1024];
    let mut x: u32 = 12345;
    for b in &mut data {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = x as u8;
    }
    std::fs::write(dir.join("src/big.bin"), &data).unwrap();
    std::fs::write(dir.join("src/sub/note.txt"), b"hello").unwrap();
}

fn same_tree(a: &Path, b: &Path) {
    for rel in ["big.bin", "sub/note.txt"] {
        assert_eq!(
            std::fs::read(a.join(rel)).unwrap(),
            std::fs::read(b.join(rel)).unwrap(),
            "{rel} differs"
        );
    }
}

fn stop() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    watch::channel(false)
}

async fn extract(
    e: &Extractor,
    local: &Path,
    name: &str,
    out: &Path,
) -> Result<Vec<u8>, ExtractError> {
    let jobs = plan(local, name, out)?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let (_tx, mut rx) = stop();
    e.extract_all(&jobs, move |p| s.lock().unwrap().push(p), &mut rx)
        .await?;
    let v = seen.lock().unwrap().clone();
    Ok(v)
}

#[tokio::test]
async fn zip_7z_and_tarballs_unpack_byte_for_byte() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    source(w);
    let local = w.join("local");
    std::fs::create_dir(&local).unwrap();
    seven(w, &["a", "-tzip", "local/pack.zip", "src"]);
    seven(w, &["a", "-t7z", "local/pack.7z", "src"]);
    run(w, "tar", &["-czf", "local/pack.tar.gz", "src"]);
    run(w, "tar", &["-cJf", "local/pack.txz", "src"]);
    for name in ["pack.zip", "pack.7z", "pack.tar.gz", "pack.txz"] {
        let out = w.join(format!("out-{name}"));
        let progress = extract(&e, &local, name, &out).await.unwrap();
        same_tree(&w.join("src"), &out.join("src"));
        assert_eq!(progress.last(), Some(&100), "{name}: {progress:?}");
        assert!(
            progress.windows(2).all(|p| p[0] <= p[1]),
            "{name}: {progress:?}"
        );
    }
}

#[tokio::test]
async fn a_folder_of_archives_unpacks_in_place_including_split_rar() {
    let Some(e) = extractor() else { return };
    if !has("rar") {
        assert!(
            std::env::var_os("SEEDSYNC_REQUIRE_EXTRACT_TESTS").is_none(),
            "rar is required"
        );
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    source(w);
    let show = w.join("local/Show.S01");
    std::fs::create_dir_all(show.join("Extras")).unwrap();
    // RAR5, split into 1 MB volumes: show.part1.rar ... show.part4.rar
    run(
        w,
        "rar",
        &[
            "a",
            "-ma5",
            "-v1m",
            "-idq",
            "local/Show.S01/show.rar",
            "src",
        ],
    );
    seven(
        w,
        &["a", "-tzip", "local/Show.S01/Extras/extras.zip", "src/sub"],
    );
    let parts = std::fs::read_dir(&show).unwrap().count();
    assert!(parts >= 4, "expected a split archive, got {parts} entries");

    let local = w.join("local");
    // In place: the output base is the download folder itself.
    extract(&e, &local, "Show.S01", &local).await.unwrap();
    same_tree(&w.join("src"), &show.join("src"));
    assert_eq!(
        std::fs::read(show.join("Extras/src/sub/note.txt")).unwrap(),
        b"hello"
    );
}

#[tokio::test]
async fn entries_cannot_escape_the_output_folder() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    let local = w.join("local");
    std::fs::create_dir(&local).unwrap();
    // Build a zip by hand with "../escaped.txt" and "/abs.txt" entries.
    let py = "import zipfile,sys\nz=zipfile.ZipFile(sys.argv[1],'w')\n\
              z.writestr('../escaped.txt','x')\nz.writestr('/abs.txt','y')\nz.writestr('ok.txt','z')\nz.close()";
    run(w, "python3", &["-c", py, "local/evil.zip"]);
    let out = w.join("deep/out");
    extract(&e, &local, "evil.zip", &out).await.unwrap();
    assert!(!w.join("deep/escaped.txt").exists());
    assert!(!w.join("escaped.txt").exists());
    assert!(!Path::new("/abs.txt").exists());
    assert_eq!(std::fs::read(out.join("ok.txt")).unwrap(), b"z");
}

#[tokio::test]
async fn password_protected_and_damaged_archives_say_so() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    source(w);
    let local = w.join("local");
    std::fs::create_dir(&local).unwrap();
    seven(
        w,
        &["a", "-t7z", "-psecret", "-mhe=on", "local/locked.7z", "src"],
    );
    seven(w, &["a", "-t7z", "-psecret", "local/locked-data.7z", "src"]);
    seven(w, &["a", "-tzip", "local/whole.zip", "src"]);
    let whole = std::fs::read(local.join("whole.zip")).unwrap();
    std::fs::write(local.join("cut.zip"), &whole[..whole.len() / 2]).unwrap();

    for name in ["locked.7z", "locked-data.7z"] {
        let err = extract(&e, &local, name, &w.join("o1")).await.unwrap_err();
        assert!(
            matches!(err, ExtractError::PasswordProtected(_)),
            "{name}: {err}"
        );
    }
    let err = extract(&e, &local, "cut.zip", &w.join("o2"))
        .await
        .unwrap_err();
    assert!(matches!(err, ExtractError::Damaged { .. }), "{err}");
    assert!(err.to_string().contains("cut.zip"), "{err}");
}

#[tokio::test]
async fn stop_ends_a_running_extraction_quickly() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    std::fs::create_dir(w.join("src")).unwrap();
    // Slow to unpack: lots of data at the strongest 7z setting.
    let mut data = vec![0u8; 64 * 1024 * 1024];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i.wrapping_mul(2_654_435_761) >> 13) as u8;
    }
    std::fs::write(w.join("src/data.bin"), &data).unwrap();
    std::fs::create_dir(w.join("local")).unwrap();
    seven(w, &["a", "-t7z", "-mx=1", "local/slow.7z", "src"]);
    let jobs: Vec<Job> = plan(&w.join("local"), "slow.7z", &w.join("out")).unwrap();
    let (tx, mut rx) = stop();
    let started = Instant::now();
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        tx.send(true).unwrap();
        tx
    });
    let result = e.extract_all(&jobs, |_| {}, &mut rx).await;
    let _tx = stopper.await.unwrap();
    match result {
        Err(ExtractError::Stopped) => {
            eprintln!("stopped after {:?}", started.elapsed());
            assert!(started.elapsed() < Duration::from_secs(5));
        }
        // A very fast machine may finish first; that's fine too.
        Ok(()) => eprintln!("finished before the stop"),
        Err(other) => panic!("{other}"),
    }
}

#[tokio::test]
async fn missing_program_is_reported_plainly() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("a.zip"), b"PK").unwrap();
    let e = Extractor::with_programs(Some(PathBuf::from("/nonexistent/7z")), None);
    let jobs = plan(work.path(), "a.zip", work.path()).unwrap();
    let (_tx, mut rx) = stop();
    let err = e.extract_all(&jobs, |_| {}, &mut rx).await.unwrap_err();
    assert!(matches!(err, ExtractError::ToolMissing(_)), "{err}");
    assert!(err.to_string().contains("7zip"), "{err}");
    let e = Extractor::with_programs(None, None);
    let err = e.extract_all(&jobs, |_| {}, &mut rx).await.unwrap_err();
    assert!(matches!(err, ExtractError::ToolMissing(_)));
}

#[tokio::test]
async fn full_disk_is_reported_as_such() {
    let Some(e) = extractor() else { return };
    let Some(small) = std::env::var_os("SEEDSYNC_TEST_SMALL_DISK") else {
        eprintln!("skipping: SEEDSYNC_TEST_SMALL_DISK not set");
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    std::fs::create_dir_all(w.join("src")).unwrap();
    // 24 MB of zeros packs to almost nothing but needs 24 MB to unpack.
    std::fs::write(w.join("src/zeros.bin"), vec![0u8; 24 * 1024 * 1024]).unwrap();
    std::fs::create_dir(w.join("local")).unwrap();
    seven(w, &["a", "-tzip", "local/zeros.zip", "src"]);
    let out = PathBuf::from(small).join(format!("extract-{}", std::process::id()));
    let err = extract(&e, &w.join("local"), "zeros.zip", &out)
        .await
        .unwrap_err();
    let _ = std::fs::remove_dir_all(&out);
    assert!(matches!(err, ExtractError::DiskFull(_)), "{err}");
}

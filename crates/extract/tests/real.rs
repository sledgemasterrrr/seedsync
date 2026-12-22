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

/// Everything in a folder (hidden staging folders included), sorted.
fn entries(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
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
            // Nothing half-extracted is left behind.
            assert_eq!(entries(&w.join("out")), Vec::<String>::new());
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

/// Review finding 4: extraction never replaces a different existing file
/// unless asked, and a refused extraction changes nothing at all.
#[tokio::test]
async fn existing_files_are_only_replaced_when_asked() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    source(w);
    let local = w.join("local");
    std::fs::create_dir(&local).unwrap();
    seven(w, &["a", "-tzip", "local/pack.zip", "src"]);
    let out = w.join("out");
    std::fs::create_dir_all(out.join("src/sub")).unwrap();
    std::fs::write(out.join("src/sub/note.txt"), b"mine, keep it").unwrap();

    let err = extract(&e, &local, "pack.zip", &out).await.unwrap_err();
    assert!(matches!(err, ExtractError::WouldOverwrite { .. }), "{err}");
    assert!(err.to_string().contains("src/sub/note.txt"), "{err}");
    assert!(err.to_string().contains("Replace existing files"), "{err}");
    assert_eq!(
        std::fs::read(out.join("src/sub/note.txt")).unwrap(),
        b"mine, keep it"
    );
    assert!(!out.join("src/big.bin").exists(), "nothing may be moved in");
    assert_eq!(entries(&out), ["src"]);

    // Asked to: replaced, and everything else lands too.
    extract(&e.clone().overwrite(true), &local, "pack.zip", &out)
        .await
        .unwrap();
    same_tree(&w.join("src"), &out.join("src"));

    // Identical files don't count as replacing anything.
    extract(&e, &local, "pack.zip", &out).await.unwrap();
    same_tree(&w.join("src"), &out.join("src"));
    assert_eq!(entries(&out), ["src"]);
}

/// A folder where one archive is fine and another is damaged: nothing from
/// either is left in the output, and no staging folder remains.
#[tokio::test]
async fn a_failed_extraction_leaves_no_partial_output() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    source(w);
    let pack = w.join("local/Pack");
    std::fs::create_dir_all(&pack).unwrap();
    seven(w, &["a", "-tzip", "local/Pack/a-good.zip", "src"]);
    let whole = std::fs::read(pack.join("a-good.zip")).unwrap();
    std::fs::write(pack.join("b-cut.zip"), &whole[..whole.len() / 2]).unwrap();
    let out = w.join("out");
    let err = extract(&e, &w.join("local"), "Pack", &out)
        .await
        .unwrap_err();
    assert!(matches!(err, ExtractError::Damaged { .. }), "{err}");
    assert_eq!(entries(&out.join("Pack")), Vec::<String>::new());

    // In place (output is the download folder): the folder holds only what
    // it held before.
    let before = entries(&pack);
    let local = w.join("local");
    extract(&e, &local, "Pack", &local).await.unwrap_err();
    assert_eq!(entries(&pack), before);
}

/// Two archives in one folder unpack into the same output folder: both
/// must land (preparing the second must not remove the first's staging).
#[tokio::test]
async fn two_archives_into_one_folder_both_land() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    source(w);
    let pack = w.join("local/Pack");
    std::fs::create_dir_all(&pack).unwrap();
    seven(w, &["a", "-tzip", "local/Pack/one.zip", "src/big.bin"]);
    seven(w, &["a", "-t7z", "local/Pack/two.7z", "src/sub"]);
    let local = w.join("local");
    let jobs = plan(&local, "Pack", &local).unwrap();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert_eq!(jobs[0].out_dir, jobs[1].out_dir);
    extract(&e, &local, "Pack", &local).await.unwrap();
    same_tree(&w.join("src"), &pack.join("src"));
    assert!(
        !entries(&pack)
            .iter()
            .any(|n| n.starts_with(".seedsync-extract")),
        "{:?}",
        entries(&pack)
    );
}

/// Two archives that would put different files at the same path: refused
/// before anything moves, even with replacing on (it can't honour both).
#[tokio::test]
async fn archives_that_clash_with_each_other_are_refused() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    let pack = w.join("local/Pack");
    std::fs::create_dir_all(w.join("a")).unwrap();
    std::fs::create_dir_all(w.join("b")).unwrap();
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::write(w.join("a/same.txt"), b"from one").unwrap();
    std::fs::write(w.join("b/same.txt"), b"from two").unwrap();
    std::fs::write(w.join("a/only-a.txt"), b"a").unwrap();
    seven(
        &w.join("a"),
        &[
            "a",
            "-tzip",
            "../local/Pack/one.zip",
            "same.txt",
            "only-a.txt",
        ],
    );
    seven(
        &w.join("b"),
        &["a", "-tzip", "../local/Pack/two.zip", "same.txt"],
    );
    let local = w.join("local");
    let err = extract(&e, &local, "Pack", &local).await.unwrap_err();
    assert!(matches!(err, ExtractError::ArchivesClash { .. }), "{err}");
    assert!(err.to_string().contains("same.txt"), "{err}");
    assert_eq!(
        entries(&pack),
        ["one.zip", "two.zip"],
        "nothing may move in"
    );
    // Replacing on changes nothing: both can't be honoured.
    let err = extract(&e.clone().overwrite(true), &local, "Pack", &local)
        .await
        .unwrap_err();
    assert!(matches!(err, ExtractError::ArchivesClash { .. }), "{err}");
    assert!(err.to_string().contains("same.txt"), "{err}");
}

/// Told to stop when everything is unpacked but nothing is moved yet (99%).
#[tokio::test]
async fn a_stop_just_before_the_move_publishes_nothing() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    source(w);
    std::fs::create_dir(w.join("local")).unwrap();
    seven(w, &["a", "-tzip", "local/pack.zip", "src"]);
    let out = w.join("out");
    let jobs = plan(&w.join("local"), "pack.zip", &out).unwrap();
    let (tx, mut rx) = stop();
    let on_progress = move |p| {
        if p == 99 {
            let _ = tx.send(true);
        }
    };
    let err = e
        .extract_all(&jobs, on_progress, &mut rx)
        .await
        .unwrap_err();
    assert!(matches!(err, ExtractError::Stopped), "{err}");
    assert_eq!(entries(&out), Vec::<String>::new());
}

/// The second archive can't be moved in (no permission): the first one's
/// files are taken back out.
#[cfg(unix)]
#[tokio::test]
async fn a_failure_while_moving_takes_everything_back() {
    use std::os::unix::fs::PermissionsExt;
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    let local = w.join("local");
    std::fs::create_dir_all(local.join("Pack")).unwrap();
    pack(
        &local.join("Pack/a.zip"),
        &[("first.txt", "new"), ("old.txt", "new")],
    );
    pack(&local.join("Pack/b.zip"), &[("locked/x.txt", "new")]);
    let out = w.join("out");
    let locked = out.join("Pack/locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(out.join("Pack/old.txt"), b"old").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(locked.join("probe"), b"").is_ok() {
        eprintln!("skipping: root ignores permissions");
        return;
    }
    let before = snapshot(&out);
    let err = extract(&e.overwrite(true), &local, "Pack", &out)
        .await
        .unwrap_err();
    assert!(matches!(err, ExtractError::Permission(_)), "{err}");
    assert_eq!(snapshot(&out), before);
}

/// dot's review: archives whose output folders nest (Pack and Pack/sub)
/// and would write the same final file are refused before anything moves.
#[tokio::test]
async fn archives_with_nested_output_folders_that_clash_are_refused() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    let pack = w.join("local/Pack");
    std::fs::create_dir_all(pack.join("sub")).unwrap();
    std::fs::create_dir_all(w.join("a/sub")).unwrap();
    std::fs::create_dir_all(w.join("b")).unwrap();
    std::fs::write(w.join("a/sub/x.txt"), b"from the outer archive").unwrap();
    std::fs::write(w.join("a/first.txt"), b"first").unwrap();
    std::fs::write(w.join("b/x.txt"), b"from the inner archive").unwrap();
    seven(
        &w.join("a"),
        &["a", "-tzip", "../local/Pack/outer.zip", "sub", "first.txt"],
    );
    seven(
        &w.join("b"),
        &["a", "-tzip", "../local/Pack/sub/inner.zip", "x.txt"],
    );
    let local = w.join("local");
    let jobs = plan(&local, "Pack", &local).unwrap();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    let err = extract(&e, &local, "Pack", &local).await.unwrap_err();
    assert!(matches!(err, ExtractError::ArchivesClash { .. }), "{err}");
    assert!(err.to_string().contains("x.txt"), "{err}");
    assert!(!pack.join("first.txt").exists(), "nothing may be published");
    assert_eq!(entries(&pack), ["outer.zip", "sub"]);
    assert_eq!(entries(&pack.join("sub")), ["inner.zip"]);
    // Replacing on changes nothing: both can't be honoured.
    let err = extract(&e.clone().overwrite(true), &local, "Pack", &local)
        .await
        .unwrap_err();
    assert!(matches!(err, ExtractError::ArchivesClash { .. }), "{err}");
    assert!(err.to_string().contains("x.txt"), "{err}");
}

/// dot's review: with replacing on, one archive's file where another
/// archive's output folder is (Pack/sub) can't both be honoured; refused
/// before anything moves.
#[tokio::test]
async fn a_file_where_another_archive_unpacks_is_refused_even_when_replacing() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    let pack = w.join("local/Pack");
    std::fs::create_dir_all(pack.join("sub")).unwrap();
    std::fs::create_dir_all(w.join("a")).unwrap();
    std::fs::create_dir_all(w.join("b")).unwrap();
    // The outer archive has a FILE called "sub".
    std::fs::write(w.join("a/sub"), b"a file named sub").unwrap();
    std::fs::write(w.join("b/x.txt"), b"inner").unwrap();
    seven(
        &w.join("a"),
        &["a", "-tzip", "../local/Pack/outer.zip", "sub"],
    );
    seven(
        &w.join("b"),
        &["a", "-tzip", "../local/Pack/sub/inner.zip", "x.txt"],
    );
    let local = w.join("local");
    for e in [e.clone().overwrite(true), e.clone()] {
        let err = extract(&e, &local, "Pack", &local).await.unwrap_err();
        assert!(matches!(err, ExtractError::ArchivesClash { .. }), "{err}");
        assert_eq!(entries(&pack), ["outer.zip", "sub"]);
        assert_eq!(entries(&pack.join("sub")), ["inner.zip"]);
    }
}

/// One archive in a random layout: where it is, and its members' contents.
type Layout = (String, Vec<(String, Vec<u8>)>);

/// Everything under `dir`: path -> file contents, or None for a folder.
fn snapshot(dir: &Path) -> std::collections::BTreeMap<String, Option<Vec<u8>>> {
    fn walk(
        root: &Path,
        dir: &Path,
        out: &mut std::collections::BTreeMap<String, Option<Vec<u8>>>,
    ) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if e.file_type().unwrap().is_dir() {
                out.insert(rel, None);
                walk(root, &p, out);
            } else {
                out.insert(rel, Some(std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// dot's suggestion: random archive layouts in one folder (outputs in
/// the same, nested and clashing places, existing files, replacing on and
/// off). Every batch either lands in full or changes nothing at all.
#[tokio::test]
async fn random_layouts_land_fully_or_change_nothing() {
    let Some(e) = extractor() else { return };
    let mut seed: u64 = 0x5eed_5eed;
    let mut rnd = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    const PLACES: [&str; 3] = ["", "sub", "sub/deep"];
    const MEMBERS: [&str; 6] = ["x", "sub", "sub/x", "y", "deep/x", "sub/deep/x"];
    let (mut landed, mut refused) = (0, 0);
    let cases: u32 = std::env::var("SEEDSYNC_RANDOM_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    for case in 0..cases {
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let pack = w.join("local/Pack");
        std::fs::create_dir_all(&pack).unwrap();
        let overwrite = rnd(2) == 1;
        // Archives: (place, members with contents).
        let mut archives: Vec<Layout> = Vec::new();
        for a in 0..2 + rnd(2) {
            let place = PLACES[rnd(3) as usize].to_owned();
            let mut members: Vec<(String, Vec<u8>)> = Vec::new();
            for _ in 0..1 + rnd(3) {
                let m = MEMBERS[rnd(6) as usize];
                // Within one archive a path can't be a file and a folder.
                let clashes = members.iter().any(|(o, _)| {
                    o == m || o.starts_with(&format!("{m}/")) || m.starts_with(&format!("{o}/"))
                });
                if !clashes {
                    members.push((m.to_owned(), format!("v{}", rnd(2)).into_bytes()));
                }
            }
            let src = w.join(format!("src{a}"));
            for (m, data) in &members {
                std::fs::create_dir_all(src.join(m).parent().unwrap()).unwrap();
                std::fs::write(src.join(m), data).unwrap();
            }
            let dir = pack.join(&place);
            std::fs::create_dir_all(&dir).unwrap();
            let archive = dir.join(format!("a{a}.zip"));
            let mut args = vec!["a", "-tzip", archive.to_str().unwrap()];
            let tops: std::collections::BTreeSet<&str> = members
                .iter()
                .map(|(m, _)| m.split('/').next().unwrap())
                .collect();
            args.extend(tops.iter().copied());
            seven(&src, &args);
            archives.push((place, members));
        }
        // Sometimes a file is already there.
        if rnd(3) == 0 {
            let place = PLACES[rnd(3) as usize];
            let m = MEMBERS[rnd(6) as usize];
            let p = pack.join(place).join(m);
            if !p.exists() && p.parent().unwrap().is_dir() {
                std::fs::write(&p, b"already here").unwrap();
            }
        }
        let before = snapshot(&pack);
        let local = w.join("local");
        let result = extract(&e.clone().overwrite(overwrite), &local, "Pack", &local).await;
        let after = snapshot(&pack);
        assert!(
            !after.keys().any(|k| k.contains(".seedsync-extract")),
            "case {case}: staging left: {after:?}"
        );
        match result {
            Err(err) => {
                refused += 1;
                assert_eq!(
                    before, after,
                    "case {case}: refused ({err}) but changed things"
                );
            }
            Ok(_) => {
                landed += 1;
                for (place, members) in &archives {
                    for (m, data) in members {
                        let rel = if place.is_empty() {
                            m.clone()
                        } else {
                            format!("{place}/{m}")
                        };
                        assert_eq!(
                            after.get(&rel),
                            Some(&Some(data.clone())),
                            "case {case} (overwrite {overwrite}): {rel} did not land"
                        );
                    }
                }
            }
        }
    }
    eprintln!("random layouts: {landed} landed in full, {refused} refused cleanly");
    assert!(landed > 3 && refused > 3, "both outcomes must be exercised");
}

/// Everything under `dir` that is a symbolic link, sorted.
#[cfg(unix)]
fn links(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let kind = e.file_type().unwrap();
            if kind.is_dir() {
                walk(root, &e.path(), out);
            } else if kind.is_symlink() {
                let p = e.path();
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Links that lead outside the output folder are left out, whatever the
/// format; the rest of the archive, inside links included, still lands.
#[cfg(unix)]
#[tokio::test]
async fn links_that_lead_outside_are_left_out() {
    use std::os::unix::fs::symlink;
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    let src = w.join("src");
    std::fs::create_dir_all(src.join("lib")).unwrap();
    std::fs::create_dir(w.join("local")).unwrap();
    std::fs::write(w.join("secret"), b"secret").unwrap();
    std::fs::write(src.join("lib/real.so.1"), b"library").unwrap();
    symlink("real.so.1", src.join("lib/real.so")).unwrap();
    symlink("../secret", src.join("relative")).unwrap();
    symlink("../../secret", src.join("lib/nested : one")).unwrap();
    symlink("/etc/hostname", src.join("absolute")).unwrap();
    let all = ["absolute", "lib", "relative"];
    let with = |first: &[&'static str]| [first, &all].concat();
    run(&src, "tar", &with(&["-czf", "../local/a.tar.gz"]));
    run(&src, "tar", &with(&["-cf", "../local/b.tar"]));
    seven(&src, &with(&["a", "-tzip", "-snl", "../local/c.zip"]));
    let mut names = vec!["a.tar.gz", "b.tar", "c.zip"];
    if has("rar") {
        run(&src, "rar", &with(&["a", "-ol", "-idq", "../local/d.rar"]));
        names.push("d.rar");
    }
    for name in names {
        let out = w.join("outs").join(name);
        extract(&e, &w.join("local"), name, &out)
            .await
            .unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(links(&out), ["lib/real.so"], "{name}");
        // Nor an empty file in a link's place.
        assert_eq!(entries(&out), ["lib"], "{name}");
        assert_eq!(
            entries(&out.join("lib")),
            ["real.so", "real.so.1"],
            "{name}"
        );
        assert_eq!(
            std::fs::read(out.join("lib/real.so")).unwrap(),
            b"library",
            "{name}"
        );
        // Again: an identical link isn't a file in the way.
        extract(&e, &w.join("local"), name, &out)
            .await
            .unwrap_or_else(|err| panic!("{name} again: {err}"));
    }

    // Nothing but such links: not a success.
    run(&src, "tar", &["-czf", "../local/only.tgz", "absolute"]);
    let out = w.join("outs/only");
    let err = extract(&e, &w.join("local"), "only.tgz", &out)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("point outside"), "{err}");
    assert_eq!(entries(&out), Vec::<String>::new());
    // The same when 7-Zip is the one leaving it out.
    run(&src, "tar", &["-cf", "../local/only.tar", "relative"]);
    let err = extract(&e, &w.join("local"), "only.tar", &out)
        .await
        .unwrap_err();
    assert!(matches!(err, ExtractError::Failed { .. }), "{err}");
    assert_eq!(entries(&out), Vec::<String>::new());
}

/// RAR archives made to break out: `../` in names, and a link followed by a
/// file "inside" it. Nothing may be written outside the output folder.
#[cfg(unix)]
#[tokio::test]
async fn malicious_rars_cannot_escape() {
    use std::os::unix::fs::symlink;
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
    std::fs::create_dir_all(w.join("local")).unwrap();
    std::fs::create_dir_all(w.join("deep/OUTSIDE")).unwrap();
    std::fs::write(w.join("evil.txt"), b"evil").unwrap();
    std::fs::write(w.join("ok.txt"), b"ok").unwrap();
    symlink("../OUTSIDE", w.join("esc")).unwrap();
    // -ap sets the folder stored in the archive.
    run(w, "rar", &["a", "-idq", "local/up.rar", "ok.txt"]);
    run(
        w,
        "rar",
        &["a", "-idq", "-ap../../up", "local/up.rar", "evil.txt"],
    );
    run(
        w,
        "rar",
        &["a", "-idq", "-ol", "local/through.rar", "esc", "ok.txt"],
    );
    run(
        w,
        "rar",
        &["a", "-idq", "-apesc", "local/through.rar", "evil.txt"],
    );
    let listed = Command::new("rar")
        .current_dir(w)
        .args(["lb", "local/up.rar"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("../../up/evil.txt"),
        "the archive must hold the bad name"
    );
    let before = |dir: &Path| {
        let mut all = snapshot(dir);
        all.retain(|k, _| !k.starts_with("deep/out"));
        all
    };
    std::fs::remove_file(w.join("esc")).unwrap();
    let untouched = before(w);
    for name in ["up.rar", "through.rar"] {
        let out = w.join(format!("deep/out-{name}"));
        let result = extract(&e, &w.join("local"), name, &out).await;
        eprintln!("{name}: {result:?}");
        assert_eq!(before(w), untouched, "{name} wrote outside its folder");
        assert_eq!(links(&out), Vec::<String>::new(), "{name}");
        match result {
            Ok(_) => assert_eq!(std::fs::read(out.join("ok.txt")).unwrap(), b"ok"),
            Err(_) => assert_eq!(entries(&out), Vec::<String>::new()),
        }
    }
}

/// Fresh folders on disks that ignore case (`SEEDSYNC_TEST_CASELESS_DIRS`,
/// separated by colons; see tests/e2e/caseless-disk.sh).
fn caseless_dirs() -> Vec<tempfile::TempDir> {
    let Some(roots) = std::env::var_os("SEEDSYNC_TEST_CASELESS_DIRS") else {
        eprintln!("skipping: SEEDSYNC_TEST_CASELESS_DIRS not set");
        return Vec::new();
    };
    std::env::split_paths(&roots)
        .map(|root| {
            let dir = tempfile::tempdir_in(&root).unwrap();
            let probe = dir.path().join("Probe");
            std::fs::write(&probe, b"").unwrap();
            assert!(
                dir.path().join("pROBE").exists(),
                "{} must ignore case",
                root.display()
            );
            std::fs::remove_file(probe).unwrap();
            dir
        })
        .collect()
}

/// Writes an archive with these members, in order.
fn pack(archive: &Path, members: &[(&str, &str)]) {
    let py = "import sys,io,zipfile,tarfile\n\
              p=sys.argv[1]; m=list(zip(sys.argv[2::2],sys.argv[3::2]))\n\
              if p.endswith('.zip'):\n\
              \x20 z=zipfile.ZipFile(p,'w')\n\
              \x20 for n,d in m: z.writestr(n,d)\n\
              \x20 z.close()\n\
              else:\n\
              \x20 t=tarfile.open(p,'w:gz')\n\
              \x20 for n,d in m:\n\
              \x20\x20 i=tarfile.TarInfo(n); i.size=len(d); t.addfile(i,io.BytesIO(d.encode()))\n\
              \x20 t.close()\n";
    let mut args = vec!["-c", py, archive.to_str().unwrap()];
    for (n, d) in members {
        args.extend([*n, *d]);
    }
    run(Path::new("/"), "python3", &args);
}

/// Reads `rel` in `dir` whatever the case of its parts, from the folder
/// listings: the Linux SMB client remembers for a second that a spelling
/// wasn't there, so opening it straight after an extraction can fail.
fn read_any_case(dir: &Path, rel: &str) -> String {
    let path = rel.split('/').fold(dir.to_path_buf(), |at, part| {
        let found: Vec<String> = entries(&at)
            .into_iter()
            .filter(|n| n.eq_ignore_ascii_case(part))
            .collect();
        assert_eq!(found.len(), 1, "{part} in {}: {found:?}", at.display());
        at.join(&found[0])
    });
    std::fs::read_to_string(path).unwrap()
}

/// Names that differ only by case: both land on a normal disk. Where case is
/// ignored one would vanish, so nothing is extracted and the error names
/// both, for one archive and for two that share an output folder.
#[tokio::test]
async fn names_differing_only_by_case() {
    let Some(e) = extractor() else { return };
    let work = tempfile::tempdir().unwrap();
    let w = work.path();
    let local = w.join("local");
    std::fs::create_dir_all(local.join("Pack")).unwrap();
    std::fs::create_dir_all(local.join("Merge")).unwrap();
    let both = [("d/README", "one"), ("d/readme", "two")];
    pack(&local.join("one.zip"), &both);
    pack(&local.join("one.tar.gz"), &both);
    pack(&local.join("Pack/a.zip"), &[("Info.txt", "one")]);
    pack(&local.join("Pack/b.zip"), &[("info.txt", "two")]);
    // Folders that differ by case merge; identical files are no loss.
    let left = [("Show/a", "a"), ("Same", "same")];
    pack(&local.join("Merge/a.zip"), &left);
    let right = [("show/b", "b"), ("same", "same")];
    pack(&local.join("Merge/b.tar.gz"), &right);

    // A normal disk (this test's temp folder) keeps every one of them.
    if !w.join("LOCAL").exists() {
        let out = w.join("out");
        let read = |p: &str| std::fs::read_to_string(out.join(p)).unwrap();
        for name in ["one.zip", "one.tar.gz", "Pack", "Merge"] {
            // The second finds the same files already there.
            extract(&e, &local, name, &out).await.unwrap();
            assert_eq!(
                (read("d/README"), read("d/readme")),
                ("one".into(), "two".into())
            );
        }
        assert_eq!(read("Pack/Info.txt"), "one");
        assert_eq!(read("Pack/info.txt"), "two");
        assert_eq!(read("Merge/Show/a"), "a");
        assert_eq!(read("Merge/show/b"), "b");
        assert_eq!(read("Merge/same"), "same");
    }

    for caseless in caseless_dirs() {
        for overwrite in [false, true] {
            let e = e.clone().overwrite(overwrite);
            let out = caseless.path().join(format!("refused-{overwrite}"));
            for name in ["one.zip", "one.tar.gz"] {
                let err = extract(&e, &local, name, &out).await.unwrap_err();
                assert!(
                    matches!(err, ExtractError::SameNameIgnoringCase { .. }),
                    "{name}: {err}"
                );
                let text = err.to_string();
                assert!(text.contains("d/README and d/readme"), "{text}");
                assert_eq!(entries(&out), Vec::<String>::new(), "{name}");
            }
            let err = extract(&e, &local, "Pack", &out).await.unwrap_err();
            assert!(matches!(err, ExtractError::ArchivesClash { .. }), "{err}");
            assert!(err.to_string().to_lowercase().contains("info.txt"), "{err}");
            assert_eq!(entries(&out.join("Pack")), Vec::<String>::new());
        }
        let out = caseless.path().join("merged");
        extract(&e, &local, "Merge", &out).await.unwrap();
        let read = |p: &str| read_any_case(&out.join("Merge"), p);
        assert_eq!((read("show/a"), read("Show/b")), ("a".into(), "b".into()));
        assert_eq!(read("SAME"), "same");
        assert_eq!(entries(&out.join("Merge")).len(), 2);

        // A file already there under another case is still not replaced unasked.
        std::fs::write(out.join("INFO.TXT"), b"mine").unwrap();
        let err = extract(&e, &local.join("Pack"), "a.zip", &out)
            .await
            .unwrap_err();
        assert!(matches!(err, ExtractError::WouldOverwrite { .. }), "{err}");
        assert_eq!(std::fs::read(out.join("INFO.TXT")).unwrap(), b"mine");
    }
}

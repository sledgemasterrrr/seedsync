//! One-time import from SeedSync v0.8.6.
//!
//! Reads `settings.cfg`, `controller.persist` and `autoqueue.persist` from the
//! old config folder and writes them into the database in one transaction.
//! The old files are only read, never changed, so they stay as a backup.
//!
//! The import is forgiving: a missing file, an unknown key or a bad value
//! becomes a warning in the [`ImportReport`] and the default is kept, instead
//! of failing the whole import.

use crate::{FileList, Store, StoreError, now, write_settings};
use rusqlite::params;
use seedsync_core::{AutoQueuePattern, Settings};
use std::collections::BTreeSet;
use std::path::Path;

/// Legacy settings file name.
pub const SETTINGS_FILE: &str = "settings.cfg";
/// Legacy downloaded/extracted state file name.
pub const CONTROLLER_PERSIST_FILE: &str = "controller.persist";
/// Legacy auto-queue patterns file name.
pub const AUTOQUEUE_PERSIST_FILE: &str = "autoqueue.persist";

/// The placeholder SeedSync v0.8.6 wrote into settings that were not set yet.
const LEGACY_PLACEHOLDER: &str = "<replace me>";

pub(crate) const META_IMPORTED_AT: &str = "legacy_imported_at";
const META_IMPORTED_FROM: &str = "legacy_imported_from";

/// What a legacy import did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportReport {
    /// True if `settings.cfg` was found and read.
    pub settings_found: bool,
    /// Number of settings taken from `settings.cfg`.
    pub settings_imported: usize,
    /// Number of downloaded file names imported.
    pub downloaded: usize,
    /// Number of extracted file names imported.
    pub extracted: usize,
    /// Number of auto-queue patterns imported.
    pub patterns: usize,
    /// Everything that was skipped or fell back to a default, in plain words.
    pub warnings: Vec<String>,
}

impl ImportReport {
    /// True if none of the three legacy files was found.
    pub fn found_nothing(&self) -> bool {
        !self.settings_found
            && self.downloaded == 0
            && self.extracted == 0
            && self.patterns == 0
            && self.warnings.is_empty()
    }
}

pub(crate) fn import(store: &mut Store, dir: &Path) -> Result<ImportReport, StoreError> {
    let mut report = ImportReport::default();

    // Read and parse everything first, then write it all in one transaction.
    let (mut settings, _) = store.load_settings()?;
    if let Some(text) = read(dir, SETTINGS_FILE)? {
        report.settings_found = true;
        import_settings(&text, &mut settings, &mut report);
    }

    let (downloaded, extracted) = match read(dir, CONTROLLER_PERSIST_FILE)? {
        Some(text) => parse_controller_persist(&text).unwrap_or_else(|e| {
            report.warnings.push(format!(
                "{CONTROLLER_PERSIST_FILE} could not be read ({e}); the list of downloaded \
                 and extracted files starts empty"
            ));
            Default::default()
        }),
        None => Default::default(),
    };

    let patterns = match read(dir, AUTOQUEUE_PERSIST_FILE)? {
        Some(text) => parse_autoqueue_persist(&text, &mut report.warnings).unwrap_or_else(|e| {
            report.warnings.push(format!(
                "{AUTOQUEUE_PERSIST_FILE} could not be read ({e}); no auto-queue patterns imported"
            ));
            Vec::new()
        }),
        None => Vec::new(),
    };

    // The old password goes in only if nobody else can read the database.
    store.check_before_saving(&settings)?;
    let tx = store.conn.transaction()?;
    write_settings(&tx, &settings)?;
    let at = now();
    for (list, names) in [
        (FileList::Downloaded, &downloaded),
        (FileList::Extracted, &extracted),
    ] {
        let sql = format!(
            "INSERT OR IGNORE INTO {} (name, recorded_at) VALUES (?1, ?2)",
            list.table()
        );
        let mut stmt = tx.prepare(&sql)?;
        for name in names {
            stmt.execute(params![name, at])?;
        }
    }
    {
        let mut stmt =
            tx.prepare("INSERT OR IGNORE INTO autoqueue_patterns (pattern) VALUES (?1)")?;
        for p in &patterns {
            stmt.execute(params![p.as_str()])?;
        }
    }
    let mut meta = tx.prepare(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )?;
    meta.execute(params![META_IMPORTED_AT, at.to_string()])?;
    meta.execute(params![META_IMPORTED_FROM, dir.display().to_string()])?;
    drop(meta);
    tx.commit()?;

    report.downloaded = downloaded.len();
    report.extracted = extracted.len();
    report.patterns = patterns.len();
    Ok(report)
}

/// Reads a legacy file. A missing file is normal and returns `None`. A
/// file that is there but can't be read (permissions, a disk error) stops
/// the whole import before anything is written, so it is not marked done
/// and is tried again on the next start instead of losing that file.
fn read(dir: &Path, name: &str) -> Result<Option<String>, StoreError> {
    let path = dir.join(name);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(StoreError::Io {
            action: "can't read the old SeedSync file",
            path,
            source,
        }),
    }
}

fn import_settings(text: &str, settings: &mut Settings, report: &mut ImportReport) {
    let parsed = parse_ini(text, &mut report.warnings);
    let mut seen = BTreeSet::new();
    for (section, key, raw) in parsed {
        // Python's ConfigParser stores a literal `%` as `%%`.
        let value = raw.replace("%%", "%");
        if Settings::keys(&section).is_none() {
            report.warnings.push(format!(
                "{SETTINGS_FILE}: skipped unknown section [{section}]"
            ));
            continue;
        }
        if !seen.insert((section.clone(), key.clone())) {
            report.warnings.push(format!(
                "{SETTINGS_FILE}: {section}.{key} appears twice; using the last value"
            ));
        }
        if value == LEGACY_PLACEHOLDER {
            // Not set up in the old app: leave it empty so the UI asks for it.
            let _ = settings.set(&section, &key, "");
            continue;
        }
        match settings.set(&section, &key, &value) {
            Ok(()) => report.settings_imported += 1,
            Err(e) => {
                let shown = if Settings::is_secret(&section, &key) {
                    "(hidden)".to_owned()
                } else {
                    format!("'{value}'")
                };
                report.warnings.push(match e {
                    seedsync_core::SettingError::InvalidValue { reason, .. } => format!(
                        "{SETTINGS_FILE}: {section}.{key} {shown} {reason}; kept the default"
                    ),
                    other => format!("{SETTINGS_FILE}: skipped {other}"),
                });
            }
        }
    }
}

/// Parses INI text the way Python's `configparser` reads `settings.cfg`:
/// `[Section]` headers, `key = value` or `key: value` lines, `#` and `;`
/// comment lines, lower-cased keys, and indented continuation lines. Returns
/// `(section, key, value)` in file order.
fn parse_ini(text: &str, warnings: &mut Vec<String>) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut section: Option<String> = None;
    for (n, line) in text.lines().enumerate() {
        let line_no = n + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        if indented && let Some(last) = out.last_mut() {
            last.2.push('\n');
            last.2.push_str(trimmed);
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
            section = Some(trimmed[1..trimmed.len() - 1].to_owned());
            continue;
        }
        let Some(sec) = &section else {
            warnings.push(format!(
                "{SETTINGS_FILE} line {line_no}: setting outside any [section], skipped"
            ));
            continue;
        };
        match trimmed.find(['=', ':']) {
            Some(i) => {
                let key = trimmed[..i].trim().to_lowercase();
                let value = trimmed[i + 1..].trim().to_owned();
                out.push((sec.clone(), key, value));
            }
            None => warnings.push(format!(
                "{SETTINGS_FILE} line {line_no}: not a 'key = value' line, skipped"
            )),
        }
    }
    out
}

/// `{"downloaded": [...], "extracted": [...]}`
fn parse_controller_persist(text: &str) -> Result<(BTreeSet<String>, BTreeSet<String>), String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let list = |key: &str| -> Result<BTreeSet<String>, String> {
        value
            .get(key)
            .and_then(|v| v.as_array())
            .ok_or_else(|| format!("missing \"{key}\" list"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("\"{key}\" holds a non-text entry"))
            })
            .collect()
    };
    Ok((list("downloaded")?, list("extracted")?))
}

/// `{"patterns": ["{\"pattern\": \"...\"}", ...]}` — each entry is itself a
/// JSON string, as SeedSync v0.8.6 wrote it.
fn parse_autoqueue_persist(
    text: &str,
    warnings: &mut Vec<String>,
) -> Result<Vec<AutoQueuePattern>, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let entries = value
        .get("patterns")
        .and_then(|v| v.as_array())
        .ok_or("missing \"patterns\" list")?;
    let mut out: Vec<AutoQueuePattern> = Vec::new();
    for entry in entries {
        let inner = entry
            .as_str()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
        let pattern = inner
            .as_ref()
            .and_then(|v| v.get("pattern"))
            .and_then(|v| v.as_str());
        match pattern.map(AutoQueuePattern::new) {
            Some(Ok(p)) => {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            _ => warnings.push(format!(
                "{AUTOQUEUE_PERSIST_FILE}: skipped an unreadable or blank pattern: {entry}"
            )),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `settings.cfg` exactly as SeedSync v0.8.6 writes it with
    /// `ConfigParser.write`, with a password holding `%`.
    const LEGACY_CFG: &str = "[General]
debug = False
verbose = True

[Lftp]
remote_address = seedbox.example.com
remote_username = sledge
remote_password = hunter%%2
remote_port = 2222
remote_path = /home/sledge/files
local_path = /downloads
remote_path_to_scan_script = /tmp
use_ssh_key = False
num_max_parallel_downloads = 3
num_max_parallel_files_per_download = 5
num_max_connections_per_root_file = 8
num_max_connections_per_dir_file = 6
num_max_total_connections = 0
use_temp_file = True

[Controller]
interval_ms_remote_scan = 60000
interval_ms_local_scan = 5000
interval_ms_downloading_scan = 500
extract_path = /extract
use_local_path_as_extract_path = False

[Web]
port = 8801

[AutoQueue]
enabled = True
patterns_only = True
auto_extract = False

";

    const LEGACY_CONTROLLER: &str = r#"{
    "downloaded": ["Show.S01E01.mkv", "Movie (2020)"],
    "extracted": ["Movie (2020)"]
}"#;

    const LEGACY_AUTOQUEUE: &str = r#"{
    "patterns": [
        "{\"pattern\": \"show.s01\"}",
        "{\"pattern\": \"*.iso\"}"
    ]
}"#;

    fn write_legacy(dir: &Path, cfg: &str, ctl: &str, aq: &str) {
        std::fs::write(dir.join(SETTINGS_FILE), cfg).unwrap();
        std::fs::write(dir.join(CONTROLLER_PERSIST_FILE), ctl).unwrap();
        std::fs::write(dir.join(AUTOQUEUE_PERSIST_FILE), aq).unwrap();
    }

    #[test]
    fn full_legacy_import_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        write_legacy(dir.path(), LEGACY_CFG, LEGACY_CONTROLLER, LEGACY_AUTOQUEUE);
        let mut store = Store::open_in_memory().unwrap();
        assert!(!store.legacy_import_done().unwrap());

        let report = store.import_legacy(dir.path()).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(report.settings_found);
        assert_eq!(report.settings_imported, 25);
        assert_eq!(
            (report.downloaded, report.extracted, report.patterns),
            (2, 1, 2)
        );
        assert!(store.legacy_import_done().unwrap());

        let (s, problems) = store.load_settings().unwrap();
        assert!(problems.is_empty());
        assert!(!s.general.debug && s.general.verbose);
        assert_eq!(s.lftp.remote_address, "seedbox.example.com");
        assert_eq!(s.lftp.remote_username, "sledge");
        assert_eq!(s.lftp.remote_password.expose(), "hunter%2");
        assert_eq!(s.lftp.remote_port.get(), 2222);
        assert_eq!(s.lftp.remote_path, "/home/sledge/files");
        assert_eq!(s.lftp.local_path, "/downloads");
        assert_eq!(s.lftp.num_max_parallel_downloads.get(), 3);
        assert_eq!(s.lftp.num_max_parallel_files_per_download.get(), 5);
        assert_eq!(s.lftp.num_max_connections_per_root_file.get(), 8);
        assert_eq!(s.lftp.num_max_connections_per_dir_file.get(), 6);
        assert_eq!(s.lftp.num_max_total_connections, 0);
        assert!(s.lftp.use_temp_file);
        assert_eq!(s.controller.interval_ms_remote_scan.get(), 60_000);
        assert_eq!(s.controller.interval_ms_local_scan.get(), 5_000);
        assert_eq!(s.controller.interval_ms_downloading_scan.get(), 500);
        assert_eq!(s.controller.extract_path, "/extract");
        assert!(!s.controller.use_local_path_as_extract_path);
        assert_eq!(s.web.port.get(), 8801);
        assert!(s.autoqueue.enabled && s.autoqueue.patterns_only && !s.autoqueue.auto_extract);

        assert_eq!(
            store.files(FileList::Downloaded).unwrap(),
            BTreeSet::from(["Movie (2020)".to_owned(), "Show.S01E01.mkv".to_owned()])
        );
        assert_eq!(
            store.files(FileList::Extracted).unwrap(),
            BTreeSet::from(["Movie (2020)".to_owned()])
        );
        let pats: Vec<String> = store
            .patterns()
            .unwrap()
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(pats, ["show.s01", "*.iso"]);
    }

    #[test]
    fn original_files_are_untouched() {
        let dir = tempfile::tempdir().unwrap();
        write_legacy(dir.path(), LEGACY_CFG, LEGACY_CONTROLLER, LEGACY_AUTOQUEUE);
        let before: Vec<_> = [
            SETTINGS_FILE,
            CONTROLLER_PERSIST_FILE,
            AUTOQUEUE_PERSIST_FILE,
        ]
        .map(|f| std::fs::read(dir.path().join(f)).unwrap())
        .to_vec();
        let mut store = Store::open_in_memory().unwrap();
        store.import_legacy(dir.path()).unwrap();
        let after: Vec<_> = [
            SETTINGS_FILE,
            CONTROLLER_PERSIST_FILE,
            AUTOQUEUE_PERSIST_FILE,
        ]
        .map(|f| std::fs::read(dir.path().join(f)).unwrap())
        .to_vec();
        assert_eq!(before, after);
    }

    #[test]
    fn import_twice_does_not_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        write_legacy(dir.path(), LEGACY_CFG, LEGACY_CONTROLLER, LEGACY_AUTOQUEUE);
        let mut store = Store::open_in_memory().unwrap();
        store.import_legacy(dir.path()).unwrap();
        store.import_legacy(dir.path()).unwrap();
        assert_eq!(store.files(FileList::Downloaded).unwrap().len(), 2);
        assert_eq!(store.patterns().unwrap().len(), 2);
    }

    #[test]
    fn fresh_legacy_install_placeholders_become_empty() {
        let cfg = LEGACY_CFG
            .replace("seedbox.example.com", LEGACY_PLACEHOLDER)
            .replace("hunter%%2", LEGACY_PLACEHOLDER);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), cfg).unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let report = store.import_legacy(dir.path()).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let (s, _) = store.load_settings().unwrap();
        assert!(s.lftp.remote_address.is_empty());
        assert!(s.lftp.remote_password.is_empty());
        assert!(s.missing_required().contains(&("Lftp", "remote_address")));
    }

    #[test]
    fn bad_values_warn_and_keep_defaults() {
        let cfg = "[Web]\nport = 0\n[Lftp]\nremote_password = 0\nnum_max_parallel_downloads = lots\nbogus = 1\n[Extra]\nx = 1\n";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), cfg).unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let report = store.import_legacy(dir.path()).unwrap();
        let (s, _) = store.load_settings().unwrap();
        assert_eq!(s.web.port.get(), 8800);
        assert_eq!(s.lftp.num_max_parallel_downloads.get(), 2);
        assert_eq!(s.lftp.remote_password.expose(), "0");
        assert_eq!(report.settings_imported, 1);
        assert_eq!(report.warnings.len(), 4, "{:?}", report.warnings);
        assert!(report.warnings.iter().any(|w| w.contains("Web.port '0'")));
        assert!(report.warnings.iter().any(|w| w.contains("[Extra]")));
    }

    /// dot's review: a legacy file that is there but can't be read must not
    /// let the import mark itself done (it would never be retried).
    #[test]
    fn unreadable_legacy_file_imports_nothing_and_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        write_legacy(dir.path(), LEGACY_CFG, LEGACY_CONTROLLER, LEGACY_AUTOQUEUE);
        // Unreadable even as root: a folder where the file should be.
        let ctl = dir.path().join(CONTROLLER_PERSIST_FILE);
        std::fs::remove_file(&ctl).unwrap();
        std::fs::create_dir(&ctl).unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let err = store.import_legacy(dir.path()).unwrap_err();
        assert!(err.to_string().contains(CONTROLLER_PERSIST_FILE), "{err}");
        assert!(!store.legacy_import_done().unwrap());
        let (s, _) = store.load_settings().unwrap();
        assert_ne!(
            s.lftp.remote_address, "seedbox.example.com",
            "nothing written"
        );

        // Readable again: the next start imports everything.
        std::fs::remove_dir(&ctl).unwrap();
        std::fs::write(&ctl, LEGACY_CONTROLLER).unwrap();
        let report = store.import_legacy(dir.path()).unwrap();
        assert_eq!(report.downloaded, 2);
        assert!(store.legacy_import_done().unwrap());
    }

    #[test]
    fn corrupt_persist_files_warn_and_continue() {
        let dir = tempfile::tempdir().unwrap();
        write_legacy(dir.path(), LEGACY_CFG, "{not json", r#"{"wrong": []}"#);
        let mut store = Store::open_in_memory().unwrap();
        let report = store.import_legacy(dir.path()).unwrap();
        assert_eq!(report.settings_imported, 25);
        assert_eq!((report.downloaded, report.patterns), (0, 0));
        assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
    }

    #[test]
    fn bad_pattern_entries_are_skipped_individually() {
        let aq =
            r#"{"patterns": ["{\"pattern\": \"good\"}", "not json", "{\"pattern\": \"  \"}", 5]}"#;
        let mut warnings = Vec::new();
        let pats = parse_autoqueue_persist(aq, &mut warnings).unwrap();
        assert_eq!(pats, vec![AutoQueuePattern::new("good").unwrap()]);
        assert_eq!(warnings.len(), 3);
    }

    #[test]
    fn empty_folder_imports_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let report = store.import_legacy(dir.path()).unwrap();
        assert!(report.found_nothing());
        assert_eq!(store.load_settings().unwrap().0, Settings::default());
    }

    #[test]
    fn ini_parser_handles_configparser_syntax() {
        let text = "# comment\n; also comment\n[Lftp]\nRemote_Address: box\n  continued\nlocal_path=/d\nno delimiter here\n";
        let mut warnings = Vec::new();
        let parsed = parse_ini(text, &mut warnings);
        assert_eq!(
            parsed,
            vec![
                (
                    "Lftp".into(),
                    "remote_address".into(),
                    "box\ncontinued".into()
                ),
                ("Lftp".into(), "local_path".into(), "/d".into()),
            ]
        );
        assert_eq!(warnings.len(), 1);
        // Keys before any section are reported, not guessed.
        let mut warnings = Vec::new();
        assert!(parse_ini("a = b\n", &mut warnings).is_empty());
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn windows_line_endings() {
        let mut warnings = Vec::new();
        let parsed = parse_ini("[Web]\r\nport = 9000\r\n", &mut warnings);
        assert_eq!(parsed, vec![("Web".into(), "port".into(), "9000".into())]);
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    /// Lines that look like `settings.cfg`, mixed with junk.
    fn cfg_line() -> impl Strategy<Value = String> {
        prop_oneof![
            "\\[(General|Lftp|Controller|Web|AutoQueue|Junk)\\]",
            "[a-z_]{1,30} ?[=:] ?\\PC{0,20}",
            "[ \t]+\\PC{0,10}",
            "[#;]\\PC{0,10}",
            "\\PC{0,30}",
        ]
    }

    proptest! {
        /// Any text at all imports without panicking.
        #[test]
        fn any_settings_text_is_safe(lines in prop::collection::vec(cfg_line(), 0..40), crlf in any::<bool>()) {
            let text = lines.join(if crlf { "\r\n" } else { "\n" });
            let mut settings = Settings::default();
            let mut report = ImportReport::default();
            import_settings(&text, &mut settings, &mut report);
        }

        /// The password never shows up in a warning, whatever else the file
        /// holds or however broken the password line is.
        #[test]
        fn password_never_in_warnings(
            secret in "[A-Za-z0-9%!]{1,16}",
            before in prop::collection::vec(cfg_line(), 0..10),
            after in prop::collection::vec(cfg_line(), 0..10),
            twice in any::<bool>(),
            section in "(Lftp|General|Web|Junk)",
        ) {
            let secret = format!("S3CR3T{secret}");
            let mut lines = before;
            lines.push(format!("[{section}]"));
            lines.push(format!("remote_password = {secret}"));
            if twice {
                lines.push(format!("remote_password = {secret}x"));
            }
            lines.extend(after);
            let mut settings = Settings::default();
            let mut report = ImportReport::default();
            import_settings(&lines.join("\n"), &mut settings, &mut report);
            for w in &report.warnings {
                prop_assert!(!w.contains("S3CR3T"), "leaked in: {}", w);
            }
        }

        #[test]
        fn any_persist_text_is_safe(text in "\\PC{0,200}") {
            let _ = parse_controller_persist(&text);
            let _ = parse_autoqueue_persist(&text, &mut Vec::new());
        }

        /// Well-formed persist files round-trip exactly.
        #[test]
        fn controller_persist_round_trips(
            downloaded in prop::collection::btree_set("\\PC{1,20}", 0..10),
            extracted in prop::collection::btree_set("\\PC{1,20}", 0..10),
        ) {
            let text = serde_json::json!({"downloaded": downloaded, "extracted": extracted}).to_string();
            let (d, e) = parse_controller_persist(&text).unwrap();
            prop_assert_eq!(d, downloaded);
            prop_assert_eq!(e, extracted);
        }

        #[test]
        fn autoqueue_persist_round_trips(patterns in prop::collection::vec("\\PC{1,20}", 0..10)) {
            let entries: Vec<String> = patterns
                .iter()
                .map(|p| serde_json::json!({"pattern": p}).to_string())
                .collect();
            let text = serde_json::json!({"patterns": entries}).to_string();
            let got = parse_autoqueue_persist(&text, &mut Vec::new()).unwrap();
            let mut want: Vec<String> = Vec::new();
            for p in patterns {
                if !p.trim().is_empty() && !want.contains(&p) {
                    want.push(p);
                }
            }
            let got: Vec<String> = got.iter().map(|p| p.as_str().to_owned()).collect();
            prop_assert_eq!(got, want);
        }
    }
}

/// Entry points for the fuzz targets in `fuzz/` (built only by cargo-fuzz).
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing {
    /// Imports `settings.cfg` text; returns the warnings.
    pub fn settings(text: &str) -> Vec<String> {
        let mut settings = seedsync_core::Settings::default();
        let mut report = super::ImportReport::default();
        super::import_settings(text, &mut settings, &mut report);
        report.warnings
    }

    /// Reads both persist files from the same text.
    pub fn persist(text: &str) {
        let _ = super::parse_controller_persist(text);
        let _ = super::parse_autoqueue_persist(text, &mut Vec::new());
    }
}

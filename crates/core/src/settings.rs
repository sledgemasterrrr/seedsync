//! Settings, with the same sections and keys as SeedSync v0.8.6's
//! `settings.cfg`, so old configs import cleanly and the UI keeps its labels.
//!
//! Each value has a type that can only hold valid values (for example a
//! connection count can never be zero), so a `Settings` value is always valid.
//! Text fields may be empty, which means "not set up yet";
//! [`Settings::missing_required`] lists what still needs filling in.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::num::{NonZeroU16, NonZeroU32};

/// A setting that could not be read or changed. Messages are for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingError {
    /// No such section.
    #[error("unknown settings section '{0}'")]
    UnknownSection(String),
    /// No such key in the section.
    #[error("unknown setting {section}.{key}")]
    UnknownKey { section: String, key: String },
    /// The value has the wrong form.
    #[error("{section}.{key}: '{value}' {reason}")]
    InvalidValue {
        section: String,
        key: String,
        value: String,
        reason: &'static str,
    },
}

/// A text value that must never be printed, such as a password.
///
/// `Debug` and `Display` show `********`. Use [`Secret::expose`] to read it.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps a secret value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    /// The real value. Only use this where it is actually needed.
    pub fn expose(&self) -> &str {
        &self.0
    }
    /// True if no value is set.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_empty() {
            "\"\""
        } else {
            "********"
        })
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// How each kind of setting value is read from and written to text.
trait SettingValue: Sized {
    fn parse(text: &str) -> Result<Self, &'static str>;
    fn format(&self) -> String;
}

impl SettingValue for String {
    fn parse(text: &str) -> Result<Self, &'static str> {
        Ok(text.trim().to_owned())
    }
    fn format(&self) -> String {
        self.clone()
    }
}

impl SettingValue for Secret {
    // Passwords are kept exactly as given, spaces included.
    fn parse(text: &str) -> Result<Self, &'static str> {
        Ok(Secret(text.to_owned()))
    }
    fn format(&self) -> String {
        self.0.clone()
    }
}

impl SettingValue for bool {
    /// Accepts the same words as Python's `strtobool`, ignoring case.
    fn parse(text: &str) -> Result<Self, &'static str> {
        match text.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" | "t" | "true" | "on" | "1" => Ok(true),
            "n" | "no" | "f" | "false" | "off" | "0" => Ok(false),
            _ => Err("must be true or false"),
        }
    }
    fn format(&self) -> String {
        self.to_string()
    }
}

impl SettingValue for u32 {
    fn parse(text: &str) -> Result<Self, &'static str> {
        text.trim()
            .parse()
            .map_err(|_| "must be a whole number, zero or greater")
    }
    fn format(&self) -> String {
        self.to_string()
    }
}

impl SettingValue for NonZeroU32 {
    fn parse(text: &str) -> Result<Self, &'static str> {
        text.trim()
            .parse()
            .map_err(|_| "must be a whole number greater than 0")
    }
    fn format(&self) -> String {
        self.to_string()
    }
}

impl SettingValue for NonZeroU16 {
    fn parse(text: &str) -> Result<Self, &'static str> {
        text.trim()
            .parse()
            .map_err(|_| "must be a port number from 1 to 65535")
    }
    fn format(&self) -> String {
        self.to_string()
    }
}

/// Which program moves the bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransferEngine {
    /// lftp, as in SeedSync v0.8.6.
    #[default]
    Lftp,
    /// SeedSync's own SFTP downloader.
    Native,
}

impl SettingValue for TransferEngine {
    fn parse(text: &str) -> Result<Self, &'static str> {
        match text.trim().to_ascii_lowercase().as_str() {
            "lftp" => Ok(Self::Lftp),
            "native" => Ok(Self::Native),
            _ => Err("must be lftp or native"),
        }
    }
    fn format(&self) -> String {
        match self {
            Self::Lftp => "lftp",
            Self::Native => "native",
        }
        .to_owned()
    }
}

const fn nz32(n: u32) -> NonZeroU32 {
    match NonZeroU32::new(n) {
        Some(v) => v,
        None => NonZeroU32::MIN,
    }
}

const fn nz16(n: u16) -> NonZeroU16 {
    match NonZeroU16::new(n) {
        Some(v) => v,
        None => NonZeroU16::MIN,
    }
}

/// Defines one settings section: the struct, its defaults, and text access
/// to each key by name.
macro_rules! section {
    (
        $(#[$meta:meta])*
        $name:ident = $label:literal {
            $( $(#[$fmeta:meta])* $field:ident : $ty:ty = $default:expr ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct $name {
            $( $(#[$fmeta])* pub $field: $ty, )*
        }

        impl Default for $name {
            fn default() -> Self {
                Self { $( $field: $default, )* }
            }
        }

        impl $name {
            /// The section name, as in `settings.cfg`.
            pub const SECTION: &'static str = $label;
            /// Every key in this section, in file order.
            pub const KEYS: &'static [&'static str] = &[$(stringify!($field)),*];

            fn get(&self, key: &str) -> Option<String> {
                match key {
                    $( stringify!($field) => Some(SettingValue::format(&self.$field)), )*
                    _ => None,
                }
            }

            fn set(&mut self, key: &str, value: &str) -> Result<(), SettingError> {
                match key {
                    $( stringify!($field) => {
                        self.$field = <$ty as SettingValue>::parse(value).map_err(|reason| {
                            SettingError::InvalidValue {
                                section: $label.to_owned(),
                                key: key.to_owned(),
                                value: value.to_owned(),
                                reason,
                            }
                        })?;
                        Ok(())
                    } )*
                    _ => Err(SettingError::UnknownKey {
                        section: $label.to_owned(),
                        key: key.to_owned(),
                    }),
                }
            }
        }
    };
}

section! {
    /// Logging.
    General = "General" {
        /// Log debug messages.
        debug: bool = false,
        /// Log extra detail about transfers.
        verbose: bool = false,
    }
}

section! {
    /// Seedbox connection and transfer speed settings.
    Lftp = "Lftp" {
        /// Seedbox host name or IP address.
        remote_address: String = String::new(),
        /// SSH user name.
        remote_username: String = String::new(),
        /// SSH password. Not needed when `use_ssh_key` is on.
        remote_password: Secret = Secret::default(),
        /// SSH port.
        remote_port: NonZeroU16 = nz16(22),
        /// Folder on the seedbox to sync from.
        remote_path: String = String::new(),
        /// Local folder to download into.
        local_path: String = String::new(),
        /// Where the legacy scanner helper was installed on the seedbox.
        remote_path_to_scan_script: String = "/tmp".to_owned(),
        /// Log in with an SSH key instead of a password.
        use_ssh_key: bool = false,
        /// Downloads that run at the same time.
        num_max_parallel_downloads: NonZeroU32 = nz32(2),
        /// Files transferred at the same time inside one folder download.
        num_max_parallel_files_per_download: NonZeroU32 = nz32(4),
        /// Connections per file for a single-file download.
        num_max_connections_per_root_file: NonZeroU32 = nz32(4),
        /// Connections per file inside a folder download.
        num_max_connections_per_dir_file: NonZeroU32 = nz32(4),
        /// Cap on all connections together. 0 means no cap.
        num_max_total_connections: u32 = 16,
        /// Download to a temporary name and rename when done.
        use_temp_file: bool = false,
        /// Which downloader to use. New in the Rust version; lftp unless
        /// changed.
        transfer_engine: TransferEngine = TransferEngine::Lftp,
    }
}

section! {
    /// Scan timing and extraction.
    Controller = "Controller" {
        /// How often to scan the seedbox, in milliseconds.
        interval_ms_remote_scan: NonZeroU32 = nz32(30_000),
        /// How often to scan the local folder, in milliseconds.
        interval_ms_local_scan: NonZeroU32 = nz32(10_000),
        /// How often to refresh progress while downloading, in milliseconds.
        interval_ms_downloading_scan: NonZeroU32 = nz32(1_000),
        /// Where archives are extracted when not extracting in place.
        extract_path: String = "/tmp".to_owned(),
        /// Extract next to the download instead of into `extract_path`.
        use_local_path_as_extract_path: bool = true,
        /// Let extracted files replace different files already in the
        /// extract folder. Off: such an extraction fails and changes
        /// nothing. New in SeedSync Revamped 1.0.1.
        extract_overwrite: bool = false,
    }
}

section! {
    /// The web UI.
    Web = "Web" {
        /// Port the web UI listens on.
        port: NonZeroU16 = nz16(8800),
        /// Host names, besides IP addresses and local names, that the web
        /// UI answers to (comma-separated; `*.example.com` matches any
        /// sub-domain; `*` turns the check off). Guards against DNS
        /// rebinding.
        allowed_hosts: String = String::new(),
    }
}

section! {
    /// Automatic queueing of new files.
    AutoQueue = "AutoQueue" {
        /// Queue new files automatically.
        enabled: bool = true,
        /// Only auto-queue files that match a pattern.
        patterns_only: bool = false,
        /// Extract archives automatically after download.
        auto_extract: bool = true,
    }
}

/// All settings. Defaults match a fresh SeedSync v0.8.6 install.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `[General]`
    pub general: General,
    /// `[Lftp]`
    pub lftp: Lftp,
    /// `[Controller]`
    pub controller: Controller,
    /// `[Web]`
    pub web: Web,
    /// `[AutoQueue]`
    pub autoqueue: AutoQueue,
}

impl Settings {
    /// Section names, in file order.
    pub const SECTIONS: [&'static str; 5] = [
        General::SECTION,
        Lftp::SECTION,
        Controller::SECTION,
        Web::SECTION,
        AutoQueue::SECTION,
    ];

    /// The keys of one section.
    pub fn keys(section: &str) -> Option<&'static [&'static str]> {
        Some(match section {
            General::SECTION => General::KEYS,
            Lftp::SECTION => Lftp::KEYS,
            Controller::SECTION => Controller::KEYS,
            Web::SECTION => Web::KEYS,
            AutoQueue::SECTION => AutoQueue::KEYS,
            _ => return None,
        })
    }

    /// Reads one value as text. Secrets come back in clear text: callers that
    /// show values to users must mask them.
    pub fn get(&self, section: &str, key: &str) -> Result<String, SettingError> {
        let value = match section {
            General::SECTION => self.general.get(key),
            Lftp::SECTION => self.lftp.get(key),
            Controller::SECTION => self.controller.get(key),
            Web::SECTION => self.web.get(key),
            AutoQueue::SECTION => self.autoqueue.get(key),
            _ => return Err(SettingError::UnknownSection(section.to_owned())),
        };
        value.ok_or_else(|| SettingError::UnknownKey {
            section: section.to_owned(),
            key: key.to_owned(),
        })
    }

    /// Changes one value from text. On error nothing changes.
    pub fn set(&mut self, section: &str, key: &str, value: &str) -> Result<(), SettingError> {
        match section {
            General::SECTION => self.general.set(key, value),
            Lftp::SECTION => self.lftp.set(key, value),
            Controller::SECTION => self.controller.set(key, value),
            Web::SECTION => self.web.set(key, value),
            AutoQueue::SECTION => self.autoqueue.set(key, value),
            _ => Err(SettingError::UnknownSection(section.to_owned())),
        }
    }

    /// Every `(section, key, value)` as text, in file order.
    pub fn entries(&self) -> Vec<(&'static str, &'static str, String)> {
        let mut out = Vec::new();
        for section in Self::SECTIONS {
            for &key in Self::keys(section).unwrap_or_default() {
                if let Ok(value) = self.get(section, key) {
                    out.push((section, key, value));
                }
            }
        }
        out
    }

    /// True if the key holds a secret that must be masked when shown.
    pub fn is_secret(section: &str, key: &str) -> bool {
        section == Lftp::SECTION && key == "remote_password"
    }

    /// Settings that must be filled in before SeedSync can connect, as
    /// `(section, key)`. Empty when everything needed is set.
    pub fn missing_required(&self) -> Vec<(&'static str, &'static str)> {
        let l = &self.lftp;
        let mut missing = Vec::new();
        let mut need = |empty: bool, key: &'static str| {
            if empty {
                missing.push((Lftp::SECTION, key));
            }
        };
        need(l.remote_address.is_empty(), "remote_address");
        need(l.remote_username.is_empty(), "remote_username");
        need(
            !l.use_ssh_key && l.remote_password.is_empty(),
            "remote_password",
        );
        need(l.remote_path.is_empty(), "remote_path");
        need(l.local_path.is_empty(), "local_path");
        if !self.controller.use_local_path_as_extract_path
            && self.controller.extract_path.is_empty()
        {
            missing.push((Controller::SECTION, "extract_path"));
        }
        missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_legacy_fresh_install() {
        let s = Settings::default();
        assert!(!s.general.debug && !s.general.verbose);
        assert_eq!(s.lftp.remote_port.get(), 22);
        assert_eq!(s.lftp.remote_path_to_scan_script, "/tmp");
        assert_eq!(s.lftp.num_max_parallel_downloads.get(), 2);
        assert_eq!(s.lftp.num_max_parallel_files_per_download.get(), 4);
        assert_eq!(s.lftp.num_max_connections_per_root_file.get(), 4);
        assert_eq!(s.lftp.num_max_connections_per_dir_file.get(), 4);
        assert_eq!(s.lftp.num_max_total_connections, 16);
        assert!(!s.lftp.use_temp_file && !s.lftp.use_ssh_key);
        assert_eq!(s.controller.interval_ms_remote_scan.get(), 30_000);
        assert_eq!(s.controller.interval_ms_local_scan.get(), 10_000);
        assert_eq!(s.controller.interval_ms_downloading_scan.get(), 1_000);
        assert_eq!(s.controller.extract_path, "/tmp");
        assert!(s.controller.use_local_path_as_extract_path);
        assert_eq!(s.web.port.get(), 8800);
        assert!(s.autoqueue.enabled && !s.autoqueue.patterns_only && s.autoqueue.auto_extract);
    }

    #[test]
    fn every_key_round_trips_through_text() {
        let mut s = Settings::default();
        for (section, key, value) in Settings::default().entries() {
            s.set(section, key, &value).unwrap();
        }
        assert_eq!(s, Settings::default());
        assert_eq!(Settings::default().entries().len(), 2 + 15 + 6 + 2 + 3);
    }

    #[test]
    fn transfer_engine_reads_and_writes_as_words() {
        let mut s = Settings::default();
        assert_eq!(s.get("Lftp", "transfer_engine").unwrap(), "lftp");
        s.set("Lftp", "transfer_engine", " Native ").unwrap();
        assert_eq!(s.lftp.transfer_engine, TransferEngine::Native);
        assert_eq!(s.get("Lftp", "transfer_engine").unwrap(), "native");
        assert!(s.set("Lftp", "transfer_engine", "ftp").is_err());
    }

    #[test]
    fn bools_accept_python_strtobool_words() {
        let mut s = Settings::default();
        for word in ["y", "YES", "t", "True", "on", "1"] {
            s.set("General", "debug", word).unwrap();
            assert!(s.general.debug, "{word}");
        }
        for word in ["n", "No", "f", "FALSE", "off", "0"] {
            s.set("General", "debug", word).unwrap();
            assert!(!s.general.debug, "{word}");
        }
        assert!(s.set("General", "debug", "maybe").is_err());
        assert!(s.set("General", "debug", "").is_err());
    }

    #[test]
    fn numbers_are_range_checked() {
        let mut s = Settings::default();
        assert!(s.set("Lftp", "num_max_parallel_downloads", "0").is_err());
        assert!(s.set("Lftp", "num_max_parallel_downloads", "-1").is_err());
        assert!(s.set("Lftp", "num_max_parallel_downloads", "abc").is_err());
        s.set("Lftp", "num_max_parallel_downloads", " 6 ").unwrap();
        assert_eq!(s.lftp.num_max_parallel_downloads.get(), 6);
        // Total connections may be 0 (no cap).
        s.set("Lftp", "num_max_total_connections", "0").unwrap();
        assert_eq!(s.lftp.num_max_total_connections, 0);
        assert!(s.set("Web", "port", "0").is_err());
        assert!(s.set("Web", "port", "70000").is_err());
        s.set("Web", "port", "8080").unwrap();
        assert_eq!(s.web.port.get(), 8080);
    }

    #[test]
    fn failed_set_changes_nothing() {
        let mut s = Settings::default();
        let err = s.set("Web", "port", "nope").unwrap_err();
        assert_eq!(s, Settings::default());
        assert_eq!(
            err.to_string(),
            "Web.port: 'nope' must be a port number from 1 to 65535"
        );
    }

    #[test]
    fn unknown_section_and_key() {
        let mut s = Settings::default();
        assert_eq!(
            s.set("Nope", "x", "1"),
            Err(SettingError::UnknownSection("Nope".into()))
        );
        assert!(matches!(
            s.set("Web", "nope", "1"),
            Err(SettingError::UnknownKey { .. })
        ));
        assert!(s.get("Web", "nope").is_err());
    }

    #[test]
    fn password_kept_exactly_and_never_printed() {
        let mut s = Settings::default();
        s.set("Lftp", "remote_password", " p@ss word% ").unwrap();
        assert_eq!(s.lftp.remote_password.expose(), " p@ss word% ");
        let debug = format!("{s:?}");
        assert!(!debug.contains("p@ss"), "{debug}");
        assert!(Settings::is_secret("Lftp", "remote_password"));
    }

    #[test]
    fn missing_required_lists_connection_fields() {
        let mut s = Settings::default();
        assert_eq!(s.missing_required().len(), 5);
        s.lftp.remote_address = "box".into();
        s.lftp.remote_username = "me".into();
        s.lftp.remote_path = "/data".into();
        s.lftp.local_path = "/downloads".into();
        assert_eq!(s.missing_required(), vec![("Lftp", "remote_password")]);
        s.lftp.use_ssh_key = true;
        assert!(s.missing_required().is_empty());
        s.controller.use_local_path_as_extract_path = false;
        s.controller.extract_path.clear();
        assert_eq!(s.missing_required(), vec![("Controller", "extract_path")]);
    }

    #[test]
    fn serde_fills_missing_fields_with_defaults() {
        let s: Settings = serde_json::from_str(r#"{"web":{"port":9000}}"#).unwrap();
        assert_eq!(s.web.port.get(), 9000);
        assert_eq!(s.lftp, Lftp::default());
        assert!(serde_json::from_str::<Settings>(r#"{"web":{"port":0}}"#).is_err());
    }
}

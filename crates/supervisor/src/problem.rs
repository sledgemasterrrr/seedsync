//! Problems the user needs to know about, each with plain steps to fix it
//! and buttons that fix it from the app where that's possible.

use serde::Serialize;

/// Something the app can do to fix a problem, offered as a button.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "action", content = "name", rename_all = "snake_case")]
pub enum FixAction {
    /// Try the failed step again right now instead of waiting.
    RetryNow,
    /// Drop the seedbox connection and connect again.
    Reconnect,
    /// Stop a download and start it again from what is already on disk.
    RestartDownload(String),
    /// Take a download out of the queue.
    ClearJob(String),
    /// Trust the seedbox's new host key. Only after a warning.
    AcceptNewHostKey,
    /// Check free disk space again now.
    RecheckDiskSpace,
    /// Open the settings page.
    OpenSettings,
}

/// What kind of problem, and for which file if it is about one file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum ProblemId {
    /// Settings are incomplete.
    NotConfigured,
    /// Can't reach the seedbox.
    SeedboxUnreachable,
    /// The seedbox refused the login.
    LoginRefused,
    /// The seedbox's host key changed.
    HostKeyChanged,
    /// The remote folder is missing or unreadable.
    RemoteFolder,
    /// The local folder is missing or unreadable.
    LocalFolder,
    /// The local disk is full.
    DiskFull,
    /// lftp is missing.
    EngineMissing,
    /// 7-Zip (the extractor) is missing.
    ExtractorMissing,
    /// A download keeps failing.
    DownloadFailing(String),
    /// A download can't write to the local folder.
    LocalPermission(String),
    /// The database could not be written.
    Database,
}

/// A problem shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// Which problem.
    pub id: ProblemId,
    /// One line saying what is wrong.
    pub title: String,
    /// The technical detail (the error message), for the curious.
    pub detail: String,
    /// What to do, in order.
    pub steps: Vec<String>,
    /// Buttons that fix it from the app.
    pub actions: Vec<FixAction>,
    /// True if downloads are paused until this is fixed.
    pub blocks_downloads: bool,
}

/// The words the Settings page uses for a setting key.
pub fn setting_name(key: &str) -> &str {
    match key {
        "remote_address" => "seedbox address",
        "remote_username" => "user name",
        "remote_password" => "password",
        "remote_path" => "seedbox folder",
        "local_path" => "download folder",
        "extract_path" => "extract folder",
        other => other,
    }
}

fn steps(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

impl Problem {
    pub(crate) fn not_configured(missing: &[&str]) -> Self {
        Self {
            id: ProblemId::NotConfigured,
            title: "SeedSync isn't set up yet".into(),
            detail: format!(
                "Still needed: {}.",
                missing
                    .iter()
                    .map(|k| setting_name(k))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            steps: steps(&[
                "Open Settings.",
                "Fill in the seedbox address, user name, password (or turn on SSH key), the seedbox folder and the download folder.",
                "Save. SeedSync connects straight away.",
            ]),
            actions: vec![FixAction::OpenSettings],
            blocks_downloads: true,
        }
    }

    pub(crate) fn unreachable(detail: String) -> Self {
        Self {
            id: ProblemId::SeedboxUnreachable,
            title: "Can't reach the seedbox, retrying on its own".into(),
            detail,
            steps: steps(&[
                "Wait a minute: SeedSync keeps retrying and picks up where it left off.",
                "Check the seedbox is online (log in to its web panel or try SSH from another device).",
                "Check the address and port in Settings. SFTP usually uses port 22.",
                "If your internet is down, nothing to do here: it reconnects when it's back.",
            ]),
            actions: vec![
                FixAction::RetryNow,
                FixAction::Reconnect,
                FixAction::OpenSettings,
            ],
            blocks_downloads: false,
        }
    }

    pub(crate) fn login_refused(detail: String) -> Self {
        Self {
            id: ProblemId::LoginRefused,
            title: "The seedbox refused the login".into(),
            detail,
            steps: steps(&[
                "Open Settings and check the user name and password, or the SSH key setting.",
                "If you changed the password at your seedbox provider, enter the new one.",
                "Save. SeedSync tries again right away; it won't keep retrying a wrong password, so your seedbox doesn't lock you out.",
            ]),
            actions: vec![FixAction::OpenSettings, FixAction::RetryNow],
            blocks_downloads: true,
        }
    }

    pub(crate) fn host_key_changed(detail: String) -> Self {
        Self {
            id: ProblemId::HostKeyChanged,
            title: "The seedbox's identity changed, downloads are paused".into(),
            detail,
            steps: steps(&[
                "This is normal if your provider reinstalled or moved your seedbox. Check their emails or status page.",
                "If you didn't expect it, don't accept it: someone could be intercepting the connection. Contact your provider.",
                "If it's expected, press Trust the new key. SeedSync records the new identity and carries on.",
            ]),
            actions: vec![FixAction::AcceptNewHostKey],
            blocks_downloads: true,
        }
    }

    pub(crate) fn remote_folder(detail: String) -> Self {
        Self {
            id: ProblemId::RemoteFolder,
            title: "The seedbox folder can't be read".into(),
            detail,
            steps: steps(&[
                "Open Settings and check the seedbox folder path (for example /home/you/downloads/complete).",
                "Make sure the folder exists on the seedbox and your user can read it.",
                "Save, or press Try again now once it's fixed.",
            ]),
            actions: vec![FixAction::OpenSettings, FixAction::RetryNow],
            blocks_downloads: true,
        }
    }

    pub(crate) fn local_folder(detail: String) -> Self {
        Self {
            id: ProblemId::LocalFolder,
            title: "The local download folder can't be read".into(),
            detail,
            steps: steps(&[
                "Check the local folder in Settings exists.",
                "On Unraid or Docker, check the /downloads path mapping in the container settings.",
                "Check the folder belongs to the user SeedSync runs as (PUID and PGID on Unraid).",
            ]),
            actions: vec![FixAction::OpenSettings, FixAction::RetryNow],
            blocks_downloads: true,
        }
    }

    pub(crate) fn disk_full(detail: String) -> Self {
        Self {
            id: ProblemId::DiskFull,
            title: "The local disk is full, downloads are paused".into(),
            detail,
            steps: steps(&[
                "Free up space on the disk that holds your download folder.",
                "SeedSync checks again every 30 seconds and resumes by itself. Nothing already downloaded is lost.",
                "Press Check disk space again to resume straight away.",
            ]),
            actions: vec![FixAction::RecheckDiskSpace],
            blocks_downloads: true,
        }
    }

    pub(crate) fn extractor_missing(detail: String) -> Self {
        Self {
            id: ProblemId::ExtractorMissing,
            title: "7-Zip, the extraction program, isn't installed".into(),
            detail,
            steps: steps(&[
                "If you use the Docker image or Unraid, update the container: 7-Zip comes with it.",
                "On Debian or Ubuntu, run: sudo apt install 7zip 7zip-rar (7zip-rar is in the non-free or multiverse section and adds RAR support).",
                "Press Try again now afterwards. Downloads carry on meanwhile.",
            ]),
            actions: vec![FixAction::RetryNow],
            blocks_downloads: false,
        }
    }

    pub(crate) fn engine_missing(detail: String) -> Self {
        Self {
            id: ProblemId::EngineMissing,
            title: "lftp, the download program, isn't installed".into(),
            detail,
            steps: steps(&[
                "If you use the Docker image or Unraid, update the container: lftp comes with it.",
                "On Debian or Ubuntu, run: sudo apt install lftp",
                "Press Try again now afterwards.",
            ]),
            actions: vec![FixAction::RetryNow],
            blocks_downloads: true,
        }
    }

    pub(crate) fn download_failing(name: &str, attempts: u32, detail: String) -> Self {
        Self {
            id: ProblemId::DownloadFailing(name.to_owned()),
            title: format!("'{name}' failed {attempts} times in a row, still retrying"),
            detail,
            steps: steps(&[
                "SeedSync keeps retrying with longer waits and resumes from what's already on disk.",
                "If the file is still being written on the seedbox, it finishes once the seedbox is done.",
                "Press Restart download to try again now, or Remove from queue to stop trying.",
            ]),
            actions: vec![
                FixAction::RestartDownload(name.to_owned()),
                FixAction::ClearJob(name.to_owned()),
            ],
            blocks_downloads: false,
        }
    }

    pub(crate) fn keeps_differing(name: &str, attempts: u32, detail: String) -> Self {
        Self {
            id: ProblemId::DownloadFailing(name.to_owned()),
            title: format!(
                "'{name}' didn't match the seedbox after {attempts} downloads, so SeedSync stopped trying"
            ),
            detail,
            steps: steps(&[
                "Nothing you already had was changed or deleted.",
                "The seedbox copy may be damaged, or something between here and the seedbox changes data. Try another tool on the seedbox (sha256sum) to see if the file reads correctly there.",
                "Press Restart download to try again, or Remove from queue to leave it.",
            ]),
            actions: vec![
                FixAction::RestartDownload(name.to_owned()),
                FixAction::ClearJob(name.to_owned()),
            ],
            blocks_downloads: false,
        }
    }

    pub(crate) fn keeps_changing(name: &str, attempts: u32, detail: String) -> Self {
        Self {
            id: ProblemId::DownloadFailing(name.to_owned()),
            title: format!(
                "'{name}' changed on the seedbox during {attempts} downloads, so SeedSync stopped trying"
            ),
            detail,
            steps: steps(&[
                "Nothing you already had was changed or deleted.",
                "Something on the seedbox is still writing it, often a torrent that hasn't finished or is being moved.",
                "Once it has finished on the seedbox, press Restart download, or Remove from queue to leave it.",
            ]),
            actions: vec![
                FixAction::RestartDownload(name.to_owned()),
                FixAction::ClearJob(name.to_owned()),
            ],
            blocks_downloads: false,
        }
    }

    pub(crate) fn local_permission(name: &str, detail: String) -> Self {
        Self {
            id: ProblemId::LocalPermission(name.to_owned()),
            title: format!("'{name}' can't be saved: no permission to write"),
            detail,
            steps: steps(&[
                "Check the download folder belongs to the user SeedSync runs as (PUID and PGID on Unraid).",
                "Check the disk isn't mounted read-only.",
                "Press Restart download once it's fixed.",
            ]),
            actions: vec![FixAction::RestartDownload(name.to_owned())],
            blocks_downloads: false,
        }
    }

    pub(crate) fn database(detail: String) -> Self {
        Self {
            id: ProblemId::Database,
            title: "SeedSync can't save its state".into(),
            detail,
            steps: steps(&[
                "Check the config folder (/config on Unraid) has free space and is writable.",
                "Downloads keep going, but the queue and history may not survive a restart until this is fixed.",
            ]),
            actions: vec![FixAction::RetryNow],
            blocks_downloads: false,
        }
    }
}

//! What the UI shows: the whole state in one value, replaced on every change.

use crate::problem::Problem;
use seedsync_core::ModelFile;
use serde::Serialize;

/// The seedbox connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RemoteState {
    /// Connecting or the first scan is running.
    #[default]
    Connecting,
    /// The last scan worked.
    Connected,
    /// The last scan failed for a temporary reason; retrying.
    Retrying {
        /// What went wrong.
        error: String,
        /// When the next try happens, Unix seconds.
        next_try_at: i64,
    },
    /// Stopped trying until something is fixed (see the problems).
    Failed {
        /// What went wrong.
        error: String,
    },
}

/// What the app is doing right now, for the status bar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Activity {
    /// A seedbox scan is running.
    pub scanning: bool,
    /// Downloads running.
    pub downloading: usize,
    /// Downloads waiting in the queue.
    pub waiting: usize,
    /// Set when downloads are paused, with the reason.
    pub paused_because: Option<String>,
}

/// One queue entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueView {
    /// File or folder name.
    pub name: String,
    /// True while downloading.
    pub running: bool,
    /// Failed attempts in a row.
    pub attempts: u32,
    /// The last error, if any.
    pub last_error: Option<String>,
    /// Seconds until the next try, if waiting to retry.
    pub retry_in_secs: Option<u64>,
}

/// A file downloaded before that is on the seedbox but not (fully) local.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreviouslyDownloaded {
    /// File or folder name.
    pub name: String,
    /// Size on the seedbox.
    pub remote_size: Option<u64>,
    /// Size of what is left locally, if anything.
    pub local_size: Option<u64>,
    /// True if auto-queue won't download it again.
    pub protected: bool,
}

/// An extraction that is running, waiting, or failed last time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtractView {
    /// File or folder name.
    pub name: String,
    /// True while extracting; false while waiting for its turn or failed.
    pub running: bool,
    /// Progress in percent, when known.
    pub percent: Option<u8>,
    /// Why the last try failed.
    pub error: Option<String>,
}

/// A line in the activity feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    /// When, Unix seconds.
    pub at: i64,
    /// What happened.
    pub text: String,
}

/// The whole state the UI needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    /// The file list.
    pub files: Vec<ModelFile>,
    /// The seedbox connection.
    pub remote: RemoteState,
    /// When the seedbox was last scanned, Unix seconds.
    pub last_remote_scan_at: Option<i64>,
    /// What is happening now.
    pub activity: Activity,
    /// Open problems, each with fix steps and buttons.
    pub problems: Vec<Problem>,
    /// The download queue, in order.
    pub queue: Vec<QueueView>,
    /// Files auto-queue won't download again, with Download again buttons.
    pub previously_downloaded: Vec<PreviouslyDownloaded>,
    /// Auto-queue patterns.
    pub patterns: Vec<String>,
    /// Recent events, oldest first.
    pub notices: Vec<Notice>,
    /// Extractions running, waiting or failed.
    pub extractions: Vec<ExtractView>,
    /// Names being deleted right now.
    pub deleting: Vec<String>,
}

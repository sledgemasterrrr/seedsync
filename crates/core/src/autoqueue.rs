//! Which files auto-queue picks up, and which it leaves alone because they
//! were downloaded before.
//!
//! The base rules are SeedSync v0.8.6's: look at files that are new since
//! the last model, or whose size on the seedbox changed; queue them if they
//! are on the seedbox, in the default state, and match a pattern when
//! "patterns only" is on.
//!
//! On top of that, files downloaded once are not downloaded again just
//! because the local copy was moved or deleted ("re-download protection").
//! It is on for every top-level name unless the user turns it off for that
//! name. A file still comes down again when it has grown on the seedbox
//! since it was downloaded, because then there is new content (a season
//! folder that got a new episode).

use crate::file::{FileState, ModelFile};
use crate::pattern::AutoQueuePattern;
use crate::settings::AutoQueue as AutoQueueSettings;
use std::collections::{BTreeMap, BTreeSet};

/// What SeedSync remembers about past downloads.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DownloadHistory {
    /// Names downloaded at least once, with the size on the seedbox when the
    /// download finished (`None` if unknown, such as after a legacy import).
    pub downloaded: BTreeMap<String, Option<u64>>,
    /// Names where the user turned re-download protection off.
    pub redownload_allowed: BTreeSet<String>,
}

impl DownloadHistory {
    /// True if auto-queue must leave this file alone: it was downloaded
    /// before, protection is on, and it hasn't grown on the seedbox since.
    pub fn is_protected(&self, file: &ModelFile) -> bool {
        let Some(size_then) = self.downloaded.get(&file.name) else {
            return false;
        };
        if self.redownload_allowed.contains(&file.name) {
            return false;
        }
        match (size_then, file.remote_size) {
            (Some(then), Some(now)) => now <= *then,
            _ => true,
        }
    }
}

/// The outcome of one auto-queue pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Names to queue, in model order (by name).
    pub queue: Vec<String>,
    /// Names skipped only because they were downloaded before.
    pub skipped_previously_downloaded: Vec<String>,
    /// Names to extract automatically (auto-extract on).
    pub extract: Vec<String>,
}

/// Decides what to queue and what to extract. `previous` is the model from the last pass (empty
/// on the first pass, which makes every file a candidate, as before).
pub fn decide(
    previous: &[ModelFile],
    current: &[ModelFile],
    settings: &AutoQueueSettings,
    patterns: &[AutoQueuePattern],
    history: &DownloadHistory,
) -> Decision {
    let mut decision = Decision::default();
    if !settings.enabled {
        return decision;
    }
    let before: BTreeMap<&str, &ModelFile> =
        previous.iter().map(|f| (f.name.as_str(), f)).collect();
    let matches = |file: &ModelFile| {
        !settings.patterns_only || patterns.iter().any(|p| p.matches(&file.name))
    };
    for file in current {
        let old = before.get(file.name.as_str());

        // Extract: new files, or files that just finished downloading (but
        // not ones that went back from Extracting, which means it failed).
        let extract_candidate = match old {
            None => true,
            Some(old) => {
                !matches!(old.state, FileState::Downloaded | FileState::Extracting)
                    && file.state == FileState::Downloaded
            }
        };
        if settings.auto_extract
            && extract_candidate
            && file.state == FileState::Downloaded
            && file.local_size.is_some_and(|s| s > 0)
            && file.is_extractable
            && matches(file)
        {
            decision.extract.push(file.name.clone());
        }

        let candidate = match old {
            None => true,
            Some(old) => old.remote_size != file.remote_size,
        };
        if !candidate || file.remote_size.is_none() || file.state != FileState::Default {
            continue;
        }
        if !matches(file) {
            continue;
        }
        if history.is_protected(file) {
            decision
                .skipped_previously_downloaded
                .push(file.name.clone());
        } else {
            decision.queue.push(file.name.clone());
        }
    }
    decision
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, remote: Option<u64>, state: FileState) -> ModelFile {
        let mut f = ModelFile::new(name, false).unwrap();
        f.remote_size = remote;
        f.state = state;
        f
    }

    fn on() -> AutoQueueSettings {
        AutoQueueSettings::default()
    }

    #[test]
    fn new_files_in_default_state_are_queued() {
        let cur = [
            file("a", Some(1), FileState::Default),
            file("b", Some(1), FileState::Downloaded),
            file("local-only", None, FileState::Default),
            file("c", Some(1), FileState::Deleted),
        ];
        let d = decide(&[], &cur, &on(), &[], &DownloadHistory::default());
        assert_eq!(d.queue, ["a"]);
    }

    #[test]
    fn only_new_or_changed_files() {
        let prev = [
            file("a", Some(1), FileState::Default),
            file("b", Some(1), FileState::Default),
        ];
        let cur = [
            file("a", Some(1), FileState::Default),
            file("b", Some(2), FileState::Default),
        ];
        let d = decide(&prev, &cur, &on(), &[], &DownloadHistory::default());
        assert_eq!(d.queue, ["b"]);
    }

    #[test]
    fn disabled_and_patterns_only() {
        let cur = [
            file("Show.S01E01.mkv", Some(1), FileState::Default),
            file("other", Some(1), FileState::Default),
        ];
        let mut s = on();
        s.enabled = false;
        assert!(
            decide(&[], &cur, &s, &[], &DownloadHistory::default())
                .queue
                .is_empty()
        );
        s.enabled = true;
        s.patterns_only = true;
        let p = [AutoQueuePattern::new("Show").unwrap()];
        assert_eq!(
            decide(&[], &cur, &s, &p, &DownloadHistory::default()).queue,
            ["Show.S01E01.mkv"]
        );
        assert!(
            decide(&[], &cur, &s, &[], &DownloadHistory::default())
                .queue
                .is_empty()
        );
    }

    #[test]
    fn previously_downloaded_files_are_skipped_and_reported() {
        // Moved out of the local folder: the model shows it as Default
        // (partly there) or Deleted; Default is the one auto-queue would take.
        let cur = [
            file("legacy", Some(5), FileState::Default),
            file("moved", Some(100), FileState::Default),
        ];
        let mut h = DownloadHistory::default();
        h.downloaded.insert("moved".into(), Some(100));
        h.downloaded.insert("legacy".into(), None);
        let d = decide(&[], &cur, &on(), &[], &h);
        assert!(d.queue.is_empty());
        assert_eq!(d.skipped_previously_downloaded, ["legacy", "moved"]);
    }

    #[test]
    fn protection_can_be_turned_off_per_name() {
        let cur = [file("moved", Some(100), FileState::Default)];
        let mut h = DownloadHistory::default();
        h.downloaded.insert("moved".into(), Some(100));
        h.redownload_allowed.insert("moved".into());
        assert_eq!(decide(&[], &cur, &on(), &[], &h).queue, ["moved"]);
    }

    #[test]
    fn grown_on_the_seedbox_means_new_content() {
        let prev = [file("Season", Some(100), FileState::Downloaded)];
        let cur = [file("Season", Some(150), FileState::Default)];
        let mut h = DownloadHistory::default();
        h.downloaded.insert("Season".into(), Some(100));
        assert_eq!(decide(&prev, &cur, &on(), &[], &h).queue, ["Season"]);
    }

    fn archive(name: &str, state: FileState) -> ModelFile {
        let mut f = file(name, Some(10), state);
        f.local_size = Some(10);
        f.is_extractable = true;
        f
    }

    #[test]
    fn auto_extract_follows_v0_8_6() {
        let h = DownloadHistory::default();
        // Just finished downloading: extract.
        let prev = [archive("a.rar", FileState::Downloading)];
        let cur = [archive("a.rar", FileState::Downloaded)];
        assert_eq!(decide(&prev, &cur, &on(), &[], &h).extract, ["a.rar"]);
        // A failed extraction (Extracting -> Downloaded) is not retried.
        let prev = [archive("a.rar", FileState::Extracting)];
        assert!(decide(&prev, &cur, &on(), &[], &h).extract.is_empty());
        // Already downloaded on the last pass: nothing new.
        let prev = [archive("a.rar", FileState::Downloaded)];
        assert!(decide(&prev, &cur, &on(), &[], &h).extract.is_empty());
        // New on this pass (first pass after start): extract.
        assert_eq!(decide(&[], &cur, &on(), &[], &h).extract, ["a.rar"]);
        // Not archives, not downloaded, or empty: never.
        let mut plain = archive("a.mkv", FileState::Downloaded);
        plain.is_extractable = false;
        let mut empty = archive("e.zip", FileState::Downloaded);
        empty.local_size = Some(0);
        let cur2 = [
            plain,
            empty,
            archive("x.zip", FileState::Extracted),
            archive("q.zip", FileState::Default),
        ];
        assert!(decide(&[], &cur2, &on(), &[], &h).extract.is_empty());
    }

    #[test]
    fn auto_extract_respects_its_switches_and_patterns() {
        let h = DownloadHistory::default();
        let cur = [
            archive("Show.rar", FileState::Downloaded),
            archive("other.rar", FileState::Downloaded),
        ];
        let mut s = on();
        s.auto_extract = false;
        assert!(decide(&[], &cur, &s, &[], &h).extract.is_empty());
        s.auto_extract = true;
        s.enabled = false;
        assert!(decide(&[], &cur, &s, &[], &h).extract.is_empty());
        s.enabled = true;
        s.patterns_only = true;
        let p = [AutoQueuePattern::new("show").unwrap()];
        assert_eq!(decide(&[], &cur, &s, &p, &h).extract, ["Show.rar"]);
    }
}

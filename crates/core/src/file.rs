//! The file model: one entry per top-level file or folder on the seedbox or on
//! local disk, with its sizes, progress and state.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Where a file is in its life cycle.
///
/// The first seven are SeedSync v0.8.6's states, so the UI and the rules
/// below behave as before. `Unchecked` is new: a local copy of the right
/// size that SeedSync hasn't confirmed matches the seedbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    /// Seen on the seedbox or locally, no action taken yet.
    #[default]
    Default,
    /// A transfer is running.
    Downloading,
    /// Waiting for a free transfer slot.
    Queued,
    /// Fully downloaded.
    Downloaded,
    /// Was downloaded before, but the local copy is gone.
    Deleted,
    /// Archive extraction is running.
    Extracting,
    /// Downloaded and extracted.
    Extracted,
    /// A local copy of the seedbox's exact size that SeedSync hasn't
    /// confirmed is the same file: it was already here, the seedbox has no
    /// tool to compare it, or it changed. Usable and never downloaded again
    /// on its own, but not trusted enough to delete the seedbox copy or to
    /// extract on its own.
    Unchecked,
}

impl FileState {
    /// Every state, in the order SeedSync v0.8.6 numbered them.
    pub const ALL: [FileState; 8] = [
        FileState::Default,
        FileState::Downloading,
        FileState::Queued,
        FileState::Downloaded,
        FileState::Deleted,
        FileState::Extracting,
        FileState::Extracted,
        FileState::Unchecked,
    ];

    /// A short lowercase name, as used in the API and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            FileState::Default => "default",
            FileState::Downloading => "downloading",
            FileState::Queued => "queued",
            FileState::Downloaded => "downloaded",
            FileState::Deleted => "deleted",
            FileState::Extracting => "extracting",
            FileState::Extracted => "extracted",
            FileState::Unchecked => "unchecked",
        }
    }
}

impl fmt::Display for FileState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors from building the file tree.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    /// Only folders can have children.
    #[error("cannot add '{child}' to '{parent}': '{parent}' is not a folder")]
    NotADirectory { parent: String, child: String },
    /// Names inside one folder must be unique.
    #[error("'{parent}' already contains '{child}'")]
    DuplicateChild { parent: String, child: String },
    /// A file needs a name.
    #[error("file name must not be empty")]
    EmptyName,
}

/// A file or folder, with what we know about it on both sides.
///
/// Values can be briefly inconsistent, for example a folder's size may not
/// match the sum of its children while a scan is half done. That is allowed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFile {
    /// File or folder name (not a path).
    pub name: String,
    /// True for a folder.
    pub is_dir: bool,
    /// Current state.
    pub state: FileState,
    /// Size on the seedbox in bytes, `None` if it does not exist there.
    pub remote_size: Option<u64>,
    /// Size on local disk in bytes, `None` if it does not exist locally.
    pub local_size: Option<u64>,
    /// Bytes transferred by the running job, `None` if not transferring.
    pub transferred_size: Option<u64>,
    /// Transfer speed in bytes per second, `None` if not transferring.
    pub downloading_speed: Option<u64>,
    /// Estimated seconds left, `None` if unknown.
    pub eta_secs: Option<u64>,
    /// True if this is an archive or a folder that contains archives.
    pub is_extractable: bool,
    /// Local creation time, Unix seconds.
    pub local_created: Option<i64>,
    /// Local modification time, Unix seconds.
    pub local_modified: Option<i64>,
    /// Remote creation time, Unix seconds.
    pub remote_created: Option<i64>,
    /// Remote modification time, Unix seconds.
    pub remote_modified: Option<i64>,
    /// What a running download is doing after its last byte, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    /// Children of a folder. Always empty for a file.
    pub children: Vec<ModelFile>,
}

/// What a download does between its last byte and Downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Comparing the copy with the seedbox's. Stop ends it.
    Checking,
    /// Moving the checked copy into place (and the copy it replaces out of
    /// the way). Short, and never cut off half way: Stop waits for it.
    Finishing,
}

impl ModelFile {
    /// A new file or folder in the default state with nothing known yet.
    pub fn new(name: impl Into<String>, is_dir: bool) -> Result<Self, ModelError> {
        let name = name.into();
        if name.is_empty() {
            return Err(ModelError::EmptyName);
        }
        Ok(Self {
            name,
            is_dir,
            state: FileState::Default,
            remote_size: None,
            local_size: None,
            transferred_size: None,
            downloading_speed: None,
            eta_secs: None,
            is_extractable: false,
            local_created: None,
            local_modified: None,
            remote_created: None,
            remote_modified: None,
            phase: None,
            children: Vec::new(),
        })
    }

    /// Adds a child to a folder. Fails for a file, or if the name is taken.
    pub fn add_child(&mut self, child: ModelFile) -> Result<(), ModelError> {
        if !self.is_dir {
            return Err(ModelError::NotADirectory {
                parent: self.name.clone(),
                child: child.name,
            });
        }
        if self.child(&child.name).is_some() {
            return Err(ModelError::DuplicateChild {
                parent: self.name.clone(),
                child: child.name,
            });
        }
        self.children.push(child);
        Ok(())
    }

    /// The direct child with this name.
    pub fn child(&self, name: &str) -> Option<&ModelFile> {
        self.children.iter().find(|c| c.name == name)
    }

    /// True if the file exists on the seedbox.
    pub fn exists_remotely(&self) -> bool {
        self.remote_size.is_some()
    }

    /// True if the file exists on local disk.
    pub fn exists_locally(&self) -> bool {
        self.local_size.is_some()
    }

    /// Checks whether a command may run on this file right now.
    ///
    /// The rules match SeedSync v0.8.6 exactly, including its error wording
    /// in spirit, so users see the same behaviour.
    pub fn check_command(&self, command: Command) -> Result<(), CommandError> {
        use FileState as S;
        let in_states = |allowed: &[FileState]| {
            if allowed.contains(&self.state) {
                Ok(())
            } else {
                Err(CommandError::WrongState {
                    command,
                    name: self.name.clone(),
                    state: self.state,
                })
            }
        };
        let remote = || {
            if self.exists_remotely() {
                Ok(())
            } else {
                Err(CommandError::NotOnRemote(self.name.clone()))
            }
        };
        let local = || {
            if self.exists_locally() {
                Ok(())
            } else {
                Err(CommandError::NotOnLocal(self.name.clone()))
            }
        };
        match command {
            Command::Queue => remote(),
            Command::Stop => in_states(&[S::Downloading, S::Queued]),
            Command::Extract => {
                in_states(&[S::Default, S::Downloaded, S::Extracted, S::Unchecked])?;
                local()
            }
            Command::DeleteLocal => {
                in_states(&[S::Default, S::Downloaded, S::Extracted, S::Unchecked])?;
                local()
            }
            Command::DeleteRemote => {
                in_states(&[
                    S::Default,
                    S::Downloaded,
                    S::Extracted,
                    S::Deleted,
                    S::Unchecked,
                ])?;
                remote()?;
                // Only with a copy here that matches the seedbox; otherwise
                // the user must say so explicitly (DeleteRemoteAnyway).
                match self.state {
                    S::Downloaded | S::Extracted => Ok(()),
                    S::Unchecked => Err(CommandError::CopyNotChecked(self.name.clone())),
                    _ => Err(CommandError::NoLocalCopy(self.name.clone())),
                }
            }
            Command::DeleteRemoteAnyway => {
                in_states(&[
                    S::Default,
                    S::Downloaded,
                    S::Extracted,
                    S::Deleted,
                    S::Unchecked,
                ])?;
                remote()
            }
            Command::Check => {
                in_states(&[S::Downloaded, S::Extracted, S::Unchecked])?;
                remote()?;
                local()
            }
        }
    }
}

/// An action a user (or auto-queue) can ask for on one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    /// Start or queue a download.
    Queue,
    /// Stop a queued or running download.
    Stop,
    /// Extract archives.
    Extract,
    /// Delete the local copy.
    DeleteLocal,
    /// Delete the copy on the seedbox. Needs a finished local copy.
    DeleteRemote,
    /// Delete the copy on the seedbox although there is no finished local
    /// copy (what v0.8.6's "Delete remote" allowed), after the user
    /// confirmed exactly that.
    DeleteRemoteAnyway,
    /// Compare the local copy with the seedbox's (SHA-256 on both sides)
    /// without downloading anything. A match makes it Downloaded.
    Check,
}

impl Command {
    /// Every command.
    pub const ALL: [Command; 7] = [
        Command::Queue,
        Command::Stop,
        Command::Extract,
        Command::DeleteLocal,
        Command::DeleteRemote,
        Command::DeleteRemoteAnyway,
        Command::Check,
    ];

    /// Words for error messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Command::Queue => "queue",
            Command::Stop => "stop",
            Command::Extract => "extract",
            Command::DeleteLocal => "delete locally",
            Command::DeleteRemote | Command::DeleteRemoteAnyway => "delete on the seedbox",
            Command::Check => "check",
        }
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a command was refused. Messages are written for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// The file is in a state where the command makes no sense.
    #[error("can't {command} '{name}' while it is {state}")]
    WrongState {
        command: Command,
        name: String,
        state: FileState,
    },
    /// The file is not on the seedbox.
    #[error("'{0}' does not exist on the seedbox")]
    NotOnRemote(String),
    /// The file is not on local disk.
    #[error("'{0}' does not exist locally")]
    NotOnLocal(String),
    /// Deleting on the seedbox would leave no finished copy anywhere.
    #[error(
        "'{0}' has no finished download here, so deleting it on the seedbox would lose it; confirm that you want to delete it anyway"
    )]
    NoLocalCopy(String),
    /// The local copy hasn't been confirmed to match the seedbox's.
    #[error(
        "'{0}' here hasn't been checked against the seedbox, so it may not be the same file; check it first, or confirm that you want to delete it on the seedbox anyway"
    )]
    CopyNotChecked(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(state: FileState, remote: bool, local: bool) -> ModelFile {
        let mut f = ModelFile::new("a", false).unwrap();
        f.state = state;
        f.remote_size = remote.then_some(10);
        f.local_size = local.then_some(10);
        f
    }

    /// The full table of which command is allowed in which state, taken from
    /// `Controller.__process_commands` in SeedSync v0.8.6. The file exists on
    /// both sides here, so only the state decides.
    #[test]
    fn command_state_table_matches_legacy() {
        use Command as C;
        use FileState as S;
        let allowed = |c: Command, s: FileState| -> bool {
            match c {
                C::Queue => true,
                C::Stop => matches!(s, S::Downloading | S::Queued),
                C::Extract | C::DeleteLocal => {
                    matches!(s, S::Default | S::Downloaded | S::Extracted | S::Unchecked)
                }
                // v0.8.6's "Delete remote", now behind its own confirmation.
                C::DeleteRemoteAnyway => matches!(
                    s,
                    S::Default | S::Downloaded | S::Extracted | S::Deleted | S::Unchecked
                ),
                // The plain delete needs a copy that matches the seedbox
                // (dot's review).
                C::DeleteRemote => matches!(s, S::Downloaded | S::Extracted),
                C::Check => matches!(s, S::Downloaded | S::Extracted | S::Unchecked),
            }
        };
        for c in Command::ALL {
            for s in FileState::ALL {
                let got = file(s, true, true).check_command(c).is_ok();
                assert_eq!(got, allowed(c, s), "{c:?} in {s:?}");
            }
        }
    }

    #[test]
    fn queue_needs_remote_file() {
        let err = file(FileState::Default, false, true)
            .check_command(Command::Queue)
            .unwrap_err();
        assert_eq!(err, CommandError::NotOnRemote("a".into()));
    }

    #[test]
    fn extract_and_delete_local_need_local_file() {
        for c in [Command::Extract, Command::DeleteLocal] {
            let err = file(FileState::Default, true, false)
                .check_command(c)
                .unwrap_err();
            assert_eq!(err, CommandError::NotOnLocal("a".into()));
        }
    }

    #[test]
    fn delete_remote_without_a_finished_copy_needs_the_explicit_command() {
        for s in [FileState::Default, FileState::Deleted] {
            assert_eq!(
                file(s, true, false).check_command(Command::DeleteRemote),
                Err(CommandError::NoLocalCopy("a".into())),
                "{s:?}"
            );
            assert!(
                file(s, true, false)
                    .check_command(Command::DeleteRemoteAnyway)
                    .is_ok()
            );
        }
        assert!(
            file(FileState::Downloaded, true, true)
                .check_command(Command::DeleteRemote)
                .is_ok()
        );
        // A copy of the right size that wasn't checked isn't enough.
        assert_eq!(
            file(FileState::Unchecked, true, true).check_command(Command::DeleteRemote),
            Err(CommandError::CopyNotChecked("a".into()))
        );
        assert!(
            file(FileState::Unchecked, true, true)
                .check_command(Command::DeleteRemoteAnyway)
                .is_ok()
        );
    }

    #[test]
    fn delete_remote_needs_remote_file() {
        let err = file(FileState::Deleted, false, false)
            .check_command(Command::DeleteRemote)
            .unwrap_err();
        assert_eq!(err, CommandError::NotOnRemote("a".into()));
    }

    #[test]
    fn state_is_checked_before_existence() {
        // Legacy checks state first, so a downloading file that is not local
        // reports the state problem.
        let err = file(FileState::Downloading, true, false)
            .check_command(Command::Extract)
            .unwrap_err();
        assert!(matches!(err, CommandError::WrongState { .. }));
        assert_eq!(err.to_string(), "can't extract 'a' while it is downloading");
    }

    #[test]
    fn children_only_on_folders_and_unique() {
        let mut f = ModelFile::new("f", false).unwrap();
        let c = ModelFile::new("c", false).unwrap();
        assert!(matches!(
            f.add_child(c.clone()),
            Err(ModelError::NotADirectory { .. })
        ));
        let mut d = ModelFile::new("d", true).unwrap();
        d.add_child(c.clone()).unwrap();
        assert!(matches!(
            d.add_child(c),
            Err(ModelError::DuplicateChild { .. })
        ));
        assert!(d.child("c").is_some());
    }

    #[test]
    fn empty_name_rejected() {
        assert_eq!(ModelFile::new("", false), Err(ModelError::EmptyName));
    }

    #[test]
    fn state_serializes_as_snake_case() {
        let json = serde_json::to_string(&FileState::Downloading).unwrap();
        assert_eq!(json, "\"downloading\"");
        for s in FileState::ALL {
            let back: FileState = serde_json::from_str(&format!("\"{s}\"")).unwrap();
            assert_eq!(back, s);
        }
    }
}

//! The journal of the consumer groups this process created, so the next
//! run's sweep can delete what a killed run left behind.

use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use event_broker_sdk::ConsumerGroupId;
use uuid::Uuid;

use crate::exit::BrokerFailure;

/// How long a `.tmp` journal file is considered young: its creator is
/// between opening the file and taking its lock, a few system calls.
const YOUNG_TMP: Duration = Duration::from_secs(60);

/// The v5 namespace the journal directory names are hashed in, so no context
/// name is a raw path component.
const NAMESPACE: Uuid = uuid::uuid!("9d2f4b1e-6a5c-4c8e-9b0d-3e7a1c5f8d21");

/// The journal directory and one context key's files in it.
#[derive(Debug, Clone)]
pub struct EphemeralGroups {
    /// The key's directory:
    /// `<data dir>/eventctl/ephemeral-groups/<uuid-v5(key)>`.
    dir: PathBuf,
}

impl EphemeralGroups {
    /// The journal for the context `key` names, under `data_dir`.
    #[must_use]
    pub fn new(data_dir: &Path, key: &str) -> Self {
        Self {
            dir: Self::dir_for(data_dir, key),
        }
    }

    /// The directory the journal for `key` lives in: a v5 uuid of the key,
    /// so no context name is a raw path component.
    #[must_use]
    pub fn dir_for(data_dir: &Path, key: &str) -> PathBuf {
        data_dir
            .join("eventctl")
            .join("ephemeral-groups")
            .join(Uuid::new_v5(&NAMESPACE, key.as_bytes()).to_string())
    }

    /// Reads the journal and classifies its files. Holds no broker: the
    /// caller deletes the dead groups and removes their files.
    ///
    /// # Errors
    ///
    /// [`JournalError`] when the journal directory cannot be read, or one
    /// file's lock state cannot be decided; the caller then skips the sweep
    /// and warns once.
    pub fn sweep(&self) -> Result<SweepReport, JournalError> {
        let mut report = SweepReport::default();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            // No journal was written on this context yet.
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(report),
            Err(source) => return Err(JournalError::ReadDir { source }),
        };
        for entry in entries {
            let entry = entry.map_err(|source| JournalError::ReadDir { source })?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let (group_text, tmp) = match name.strip_suffix(".tmp") {
                Some(group) => (group, true),
                None => (name.as_str(), false),
            };
            let Ok(uuid) = Uuid::try_parse(group_text) else {
                continue;
            };
            let group = ConsumerGroupId::new(uuid);
            let path = entry.path();
            if tmp && Self::age(&path)? < YOUNG_TMP {
                report.young += 1;
                continue;
            }
            let file = OpenOptions::new()
                .read(true)
                .open(&path)
                .map_err(|source| JournalError::Open { source })?;
            match file.try_lock() {
                Ok(()) => {
                    drop(file);
                    report.dead.push(group);
                }
                // Another process holds the lock: its run is alive.
                Err(std::fs::TryLockError::WouldBlock) => report.alive += 1,
                Err(std::fs::TryLockError::Error(source)) => {
                    return Err(JournalError::Lock { source });
                }
            }
        }
        Ok(report)
    }

    /// The age of the file at `path`, from its mtime; a future mtime reads
    /// as age zero.
    ///
    /// # Errors
    ///
    /// [`JournalError::Age`] when the file's metadata cannot be read.
    fn age(path: &Path) -> Result<Duration, JournalError> {
        let modified = std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .map_err(|source| JournalError::Age { source })?;
        Ok(SystemTime::now()
            .duration_since(modified)
            .unwrap_or(Duration::ZERO))
    }

    /// Records `group`: opens its `.tmp` file, takes its lock, and renames
    /// the file into place. The lock stays with the returned guard until the
    /// process ends, so the sweep reads the file as alive.
    ///
    /// # Errors
    ///
    /// [`JournalError`] when the journal directory cannot be created or the
    /// file cannot be opened, locked or renamed; what was written is removed
    /// first.
    pub fn record(&self, group: &ConsumerGroupId) -> Result<JournalLock, JournalError> {
        std::fs::create_dir_all(&self.dir).map_err(|source| JournalError::CreateDir { source })?;
        let uuid = group.as_uuid().to_string();
        let tmp = self.dir.join(format!("{uuid}.tmp"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|source| JournalError::Open { source })?;
        if let Err(source) = file.try_lock() {
            // The `.tmp` file is this call's own, so a held lock reads as a
            // broken state, not as another process's run.
            let source = match source {
                std::fs::TryLockError::WouldBlock => {
                    std::io::Error::new(std::io::ErrorKind::WouldBlock, "already locked")
                }
                std::fs::TryLockError::Error(source) => source,
            };
            drop(file);
            std::fs::remove_file(&tmp).ok();
            return Err(JournalError::Lock { source });
        }
        if let Err(source) = std::fs::rename(&tmp, self.dir.join(&uuid)) {
            drop(file);
            std::fs::remove_file(&tmp).ok();
            return Err(JournalError::Rename { source });
        }
        Ok(JournalLock { _file: file })
    }

    /// Removes `group`'s journal file, and the `.tmp` file a creator that
    /// died before the rename leaves. Best effort: a file that cannot be
    /// removed stays where it is, and the next sweep retries it.
    pub fn remove(&self, group: &ConsumerGroupId) {
        let uuid = group.as_uuid().to_string();
        std::fs::remove_file(self.dir.join(&uuid)).ok();
        std::fs::remove_file(self.dir.join(format!("{uuid}.tmp"))).ok();
    }
}

/// What one sweep found in the journal.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Groups whose journal file takes no lock and is not a young `.tmp`
    /// file: the run that wrote it is gone, and its group may still exist.
    pub dead: Vec<ConsumerGroupId>,
    /// Files skipped as young `.tmp` files.
    pub young: usize,
    /// Files skipped because another process holds their lock.
    pub alive: usize,
}

/// The lock on one journal file, held until the process ends: the sweep
/// reads it as "this run is alive".
#[derive(Debug)]
pub struct JournalLock {
    _file: File,
}

/// Why the journal could not be read or written. Names the step, never a
/// path.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    /// The journal directory could not be created.
    #[error("cannot create the group journal directory: {source}")]
    CreateDir {
        /// The file system's answer.
        #[source]
        source: std::io::Error,
    },
    /// A journal file could not be opened.
    #[error("cannot open the group journal file: {source}")]
    Open {
        /// The file system's answer.
        #[source]
        source: std::io::Error,
    },
    /// A journal file could not be locked.
    #[error("cannot lock the group journal file: {source}")]
    Lock {
        /// The file system's answer.
        #[source]
        source: std::io::Error,
    },
    /// A journal file could not be renamed into place.
    #[error("cannot rename the group journal file: {source}")]
    Rename {
        /// The file system's answer.
        #[source]
        source: std::io::Error,
    },
    /// The journal directory could not be read.
    #[error("cannot read the group journal directory: {source}")]
    ReadDir {
        /// The file system's answer.
        #[source]
        source: std::io::Error,
    },
    /// A journal file's age could not be read.
    #[error("cannot read the age of a group journal file: {source}")]
    Age {
        /// The file system's answer.
        #[source]
        source: std::io::Error,
    },
}

/// Whether one delete answer removes the journal file or keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterDelete {
    /// The group is gone: the file is removed.
    Remove,
    /// The delete answered anything else: the file is kept for the next
    /// run's sweep.
    Keep,
}

/// The journal decision on one delete answer: the file is removed when the
/// group is gone - the delete answered ok or not-found - and kept for the
/// next run's sweep on any other answer.
#[must_use]
pub fn after_delete(answer: &Result<(), BrokerFailure>) -> AfterDelete {
    match answer {
        Ok(()) => AfterDelete::Remove,
        Err(failure) => match failure.error() {
            event_broker_sdk::EventBrokerError::ConsumerGroupNotFound { .. } => AfterDelete::Remove,
            _ => AfterDelete::Keep,
        },
    }
}

#[cfg(test)]
#[path = "ephemeral_group_tests.rs"]
mod tests;

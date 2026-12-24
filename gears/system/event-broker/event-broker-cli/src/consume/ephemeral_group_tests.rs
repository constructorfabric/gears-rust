//! The group journal: the sweep's classification and a recorded entry.
//! The tests lock files and change directory modes through Unix APIs.
#![cfg(unix)]

use std::fs::OpenOptions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use event_broker_sdk::ConsumerGroupId;
use tempfile::TempDir;
use uuid::Uuid;

use super::EphemeralGroups;
use super::SweepReport;

/// The journal key of a run with a context named `e2e-a`.
const KEY: &str = "e2e-a";
const GROUP: &str = "0193abcd-0000-7000-8000-000000000001";

fn group() -> ConsumerGroupId {
    ConsumerGroupId::new(Uuid::try_parse(GROUP).expect("the group id parses"))
}

fn journal_dir(dir: &TempDir) -> PathBuf {
    let path = EphemeralGroups::dir_for(dir.path(), KEY);
    std::fs::create_dir_all(&path).expect("the journal dir is created");
    path
}

/// Writes an empty file named `name` in `dir`, its mtime `age` ago when given.
fn touch(dir: &Path, name: &str, age: Option<Duration>) {
    let path = dir.join(name);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .expect("the file is created");
    if let Some(age) = age {
        let modified = SystemTime::now()
            .checked_sub(age)
            .expect("the instant subtracts");
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .expect("the mtime is set");
    }
}

#[test]
fn a_young_tmp_file_is_skipped_by_the_sweep() {
    let dir = TempDir::new().expect("the temp dir is created");
    let journal_dir = journal_dir(&dir);
    touch(&journal_dir, &format!("{GROUP}.tmp"), None);
    let groups = EphemeralGroups::new(dir.path(), KEY);

    let report = groups.sweep().expect("the sweep reads the journal");

    assert_eq!(
        report,
        SweepReport {
            dead: Vec::new(),
            young: 1,
            alive: 0
        }
    );
}

#[test]
fn an_unlocked_tmp_file_older_than_60_s_is_reported_dead() {
    let dir = TempDir::new().expect("the temp dir is created");
    let journal_dir = journal_dir(&dir);
    touch(
        &journal_dir,
        &format!("{GROUP}.tmp"),
        Some(Duration::from_secs(61)),
    );
    let groups = EphemeralGroups::new(dir.path(), KEY);

    let report = groups.sweep().expect("the sweep reads the journal");

    assert_eq!(
        report,
        SweepReport {
            dead: vec![group()],
            young: 0,
            alive: 0
        }
    );
}

#[test]
fn a_locked_file_is_reported_alive() {
    let dir = TempDir::new().expect("the temp dir is created");
    let journal_dir = journal_dir(&dir);
    touch(&journal_dir, GROUP, None);
    let lock = OpenOptions::new()
        .read(true)
        .open(journal_dir.join(GROUP))
        .expect("the file opens");
    lock.lock().expect("the lock is taken");
    let groups = EphemeralGroups::new(dir.path(), KEY);

    let report = groups.sweep().expect("the sweep reads the journal");

    assert_eq!(
        report,
        SweepReport {
            dead: Vec::new(),
            young: 0,
            alive: 1
        }
    );
    drop(lock);
}

#[test]
fn a_record_creates_a_locked_renamed_entry() {
    let dir = TempDir::new().expect("the temp dir is created");
    let groups = EphemeralGroups::new(dir.path(), KEY);

    let lock = groups.record(&group()).expect("the group is recorded");

    let journal_dir = EphemeralGroups::dir_for(dir.path(), KEY);
    assert!(journal_dir.join(GROUP).exists());
    assert!(!journal_dir.join(format!("{GROUP}.tmp")).exists());
    let second = OpenOptions::new()
        .read(true)
        .open(journal_dir.join(GROUP))
        .expect("the file opens");
    let error = second.try_lock().expect_err("the recorded lock holds");
    assert!(matches!(error, std::fs::TryLockError::WouldBlock));
    drop(lock);
}

#[test]
fn a_creator_failure_reports_and_leaves_nothing() {
    let dir = TempDir::new().expect("the temp dir is created");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555))
        .expect("the mode is set");
    let groups = EphemeralGroups::new(dir.path(), KEY);

    let error = groups.record(&group()).expect_err("nothing can be written");

    let line = error.to_string();
    assert!(
        !line.contains(GROUP) && !line.contains(dir.path().display().to_string().as_str()),
        "no path value is quoted: {line}"
    );
    assert_eq!(
        std::fs::read_dir(dir.path())
            .expect("the dir reads")
            .count(),
        0
    );
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
        .expect("the mode is reset");
}

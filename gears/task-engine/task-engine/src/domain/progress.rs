//! Progress of running tasks.
//!
//! A worker may report progress often. The engine keeps the latest report
//! of each task in memory and writes it to the database at most once per
//! flush interval, so frequent reports cost no frequent writes.
//!
//! A report that waits is written by the flush loop of the node when its
//! turn comes, whether or not the worker calls again. A report is dropped
//! from memory once the database has it and the interval has passed, once
//! its lease is over, and in any case when it is older than a fixed
//! bound: the cache holds the tasks that report now, not every task that
//! ever reported.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use task_engine_sdk::Progress;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::repos::Fence;

/// Longest milestone or stage text, in characters.
pub const LABEL_MAX_CHARS: usize = 256;

/// Checks a progress report of a worker.
///
/// # Errors
///
/// [`DomainError::Invalid`] naming the field that is out of range.
pub fn check(progress: &Progress) -> Result<(), DomainError> {
    if progress.percent > 100 {
        return Err(DomainError::invalid("percent", "must be 0 to 100"));
    }
    for (field, label) in [
        ("milestone", &progress.milestone),
        ("stage", &progress.stage),
    ] {
        if label
            .as_ref()
            .is_some_and(|label| label.chars().count() > LABEL_MAX_CHARS)
        {
            return Err(DomainError::invalid(
                field,
                format!("must be at most {LABEL_MAX_CHARS} characters"),
            ));
        }
    }
    if let (Some(completed), Some(total)) = (progress.completed, progress.total)
        && completed > total
    {
        return Err(DomainError::invalid(
            "completed",
            "must not be above the total",
        ));
    }
    Ok(())
}

fn time_json(at: Option<OffsetDateTime>) -> Value {
    at.and_then(|at| at.format(&Rfc3339).ok())
        .map_or(Value::Null, Value::String)
}

fn time_of(value: Option<&Value>) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value?.as_str()?, &Rfc3339).ok()
}

/// The stored form of a progress report.
#[must_use]
pub fn to_json(progress: &Progress) -> Value {
    json!({
        "percent": progress.percent,
        "milestone": progress.milestone,
        "completed": progress.completed,
        "total": progress.total,
        "stage": progress.stage,
        "eta": time_json(progress.eta),
        "reported_at": time_json(progress.reported_at),
    })
}

/// Reads a stored progress report; `None` for a value that is not one.
#[must_use]
pub fn from_json(value: &Value) -> Option<Progress> {
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    Some(Progress {
        percent: u8::try_from(value.get("percent")?.as_u64()?).ok()?,
        milestone: text("milestone"),
        completed: value.get("completed").and_then(Value::as_u64),
        total: value.get("total").and_then(Value::as_u64),
        stage: text("stage"),
        eta: time_of(value.get("eta")),
        reported_at: time_of(value.get("reported_at")),
    })
}

struct Cached {
    /// The lease the report came under, and the worker that holds it.
    fence: Fence,
    /// What that worker may write: the scope its report was admitted
    /// with. A later write of the report uses the same one.
    scope: AccessScope,
    progress: Progress,
    /// When the report of this lease was last written; `None` before the
    /// first write.
    written_at: Option<Instant>,
    /// Whether the latest report is not written yet.
    dirty: bool,
    /// When the latest report came.
    reported: Instant,
}

/// A report whose write is due.
#[domain_model]
#[derive(Debug, Clone)]
pub struct DueReport {
    /// The lease the report came under.
    pub fence: Fence,
    /// The scope the report was admitted with.
    pub scope: AccessScope,
    /// The report.
    pub progress: Progress,
}

/// The latest progress report of each task a worker of this instance
/// reported on.
#[domain_model]
#[derive(Default)]
pub struct ProgressCache {
    reports: Mutex<HashMap<Uuid, Cached>>,
}

impl ProgressCache {
    /// Keeps a report. Returns whether it is time to write it: the first
    /// report of a lease, a finished one, or one after the flush interval.
    pub fn put(
        &self,
        fence: Fence,
        scope: &AccessScope,
        progress: Progress,
        flush_every: Duration,
    ) -> bool {
        let mut reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        let written_at = reports
            .get(&fence.task_id)
            .filter(|cached| cached.fence.lease_token == fence.lease_token)
            .and_then(|cached| cached.written_at);
        let due = progress.percent >= 100
            || written_at.is_none_or(|written_at| written_at.elapsed() >= flush_every);
        reports.insert(
            fence.task_id,
            Cached {
                fence,
                scope: scope.clone(),
                progress,
                written_at,
                dirty: true,
                reported: Instant::now(),
            },
        );
        due
    }

    /// The latest report of a task under the given lease, if it is not
    /// written yet.
    #[must_use]
    pub fn unwritten(&self, task_id: Uuid, lease_token: Uuid) -> Option<Progress> {
        let reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        reports
            .get(&task_id)
            .filter(|cached| cached.fence.lease_token == lease_token && cached.dirty)
            .map(|cached| cached.progress.clone())
    }

    /// Notes that `written` was stored for a task. The task has nothing
    /// left to write only when no newer report came in the meantime.
    pub fn written(&self, task_id: Uuid, lease_token: Uuid, written: &Progress) {
        let mut reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = reports
            .get_mut(&task_id)
            .filter(|cached| cached.fence.lease_token == lease_token)
        {
            cached.written_at = Some(Instant::now());
            if cached.progress == *written {
                cached.dirty = false;
            }
        }
    }

    /// The reports that wait for a write and whose turn has come: nothing
    /// of their lease is written yet, or the last write is at least
    /// `flush_every` old. With no interval: every report that waits.
    #[must_use]
    pub fn due(&self, flush_every: Duration) -> Vec<DueReport> {
        let reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        reports
            .values()
            .filter(|cached| {
                cached.dirty
                    && cached
                        .written_at
                        .is_none_or(|written_at| written_at.elapsed() >= flush_every)
            })
            .map(|cached| DueReport {
                fence: cached.fence,
                scope: cached.scope.clone(),
                progress: cached.progress.clone(),
            })
            .collect()
    }

    /// Drops the reports the cache no longer has to keep, and returns how
    /// many these were:
    ///
    /// - a report the database has, written at least `flush_every` ago:
    ///   a reader finds the same report in the database, and the next
    ///   report of the task is written at once anyway;
    /// - a report older than `abandon_after`, written or not: its task
    ///   stopped reporting and its write kept failing.
    pub fn sweep(&self, flush_every: Duration, abandon_after: Duration) -> usize {
        let mut reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        let before = reports.len();
        reports.retain(|_, cached| {
            let settled = !cached.dirty
                && cached
                    .written_at
                    .is_some_and(|written_at| written_at.elapsed() >= flush_every);
            !settled && cached.reported.elapsed() < abandon_after
        });
        before - reports.len()
    }

    /// How many tasks have a report in the cache.
    #[must_use]
    pub fn held(&self) -> usize {
        self.reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// The latest report of a task, for a reader, while the given lease
    /// holds it.
    #[must_use]
    pub fn latest(&self, task_id: Uuid, lease_token: Option<Uuid>) -> Option<Progress> {
        let reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        reports
            .get(&task_id)
            .filter(|cached| Some(cached.fence.lease_token) == lease_token)
            .map(|cached| cached.progress.clone())
    }

    /// The report of a task this node holds under the given lease, when
    /// it is later than the report a reader found in the database.
    ///
    /// The node holds what its own workers reported. With more than one
    /// node that is not always the latest: the worker may have sent its
    /// next report through another node, which wrote it. The time of the
    /// report decides, never the place it is kept in.
    #[must_use]
    pub fn later_than(
        &self,
        task_id: Uuid,
        lease_token: Option<Uuid>,
        stored: Option<&Progress>,
    ) -> Option<Progress> {
        self.latest(task_id, lease_token)
            .filter(|held| stored.is_none_or(|stored| held.reported_at > stored.reported_at))
    }

    /// Forgets a task: its lease ended.
    pub fn forget(&self, task_id: Uuid) {
        self.reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&task_id);
    }

    /// Forgets the report of one lease: its write found no task under
    /// that lease. A report a newer lease of the task made stays.
    pub fn forget_lease(&self, task_id: Uuid, lease_token: Uuid) {
        let mut reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        if reports
            .get(&task_id)
            .is_some_and(|cached| cached.fence.lease_token == lease_token)
        {
            reports.remove(&task_id);
        }
    }
}

#[cfg(test)]
#[path = "progress_tests.rs"]
mod progress_tests;

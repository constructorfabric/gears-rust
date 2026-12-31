//! The settings of one task.
//!
//! Each setting is taken from the first level that sets it: the create
//! request, then what the operator set for the task type in the
//! configuration, then the task type, then the queue, then the defaults of
//! the configuration.
//!
//! The limits are applied by where a value comes from (PRD §5.12):
//!
//! - a value the **request** sets must be inside the limits of the task
//!   type's class, or the create is refused with the name of the setting;
//! - a value the **operator** sets for the type was checked at start
//!   against the hard limits only, so it may be outside the limits of the
//!   type's class;
//! - a value the **type** sets was checked when the type was read;
//! - a value the task only **inherits** from its queue or the configuration
//!   is brought inside the limits: lowered to a maximum, raised to a minimum.

use std::time::Duration;

use task_engine_sdk::{QueueKind, RetryPolicy, Timeouts};
use toolkit_macros::domain_model;

use super::model::{
    QueueSettings, RetrySettings, SettingError, Standing, TaskTypeSettings, TimeoutSettings,
};
use super::parse::{check_retry, check_timeouts, class_limits};
use crate::config::{OnWorkerLost, TaskEngineConfig, WorkerCancel, fewer_days};

/// Random part of a delay when a request asks for jitter.
pub const REQUEST_JITTER_FACTOR: f64 = 0.2;

/// What a create request sets itself.
#[domain_model]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestSettings {
    /// Timeouts.
    pub timeouts: TimeoutSettings,
    /// Retry policy.
    pub retry: Option<RetrySettings>,
    /// Priority, `0..=1000`; lower runs first.
    pub priority: Option<u32>,
}

/// The settings a task runs with.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent rule of the task type"
)]
pub struct EffectiveSettings {
    /// Longest time in `queued`; `None` for no limit.
    pub queue_timeout_secs: Option<u32>,
    /// Longest time from claim to start. Every task has one.
    pub assignment_timeout_secs: u32,
    /// Longest time of one run. Every task has one.
    pub execution_timeout_secs: u32,
    /// Lease length. Every task has one.
    pub lease_secs: u32,
    /// Longest life of the task; `None` for no limit.
    pub lifetime_timeout_secs: Option<u32>,
    /// Retry policy.
    pub retry: RetrySettings,
    /// Retention after the task finished, in days; `0` keeps it forever.
    pub retention_days: u32,
    /// Priority; lower runs first.
    pub priority: u32,
    /// The task was registered while it ran: it never enters a queue.
    pub registered: bool,
    /// A lost worker ends the task instead of sending it back to its
    /// queue. Always set for a registered task.
    pub worker_lost_ends: bool,
    /// The worker may end the task as cancelled without a cancel request.
    pub worker_cancel: bool,
}

fn whole_secs(duration: Duration, setting: &str) -> Result<u32, SettingError> {
    // A part of a second counts as a whole second, so a timeout is never
    // shorter than what was asked for.
    let secs = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    match u32::try_from(secs) {
        Ok(secs) if secs >= 1 => Ok(secs),
        _ => Err(SettingError::new(
            setting,
            "must be between 1 second and 2^32 - 1 seconds",
        )),
    }
}

impl RequestSettings {
    /// Reads what a create request sets.
    ///
    /// # Errors
    ///
    /// Returns the setting that is malformed. The limits are checked by
    /// [`resolve`], which knows the task type.
    pub fn from_request(
        timeouts: &Timeouts,
        retry: Option<&RetryPolicy>,
        priority: Option<u32>,
    ) -> Result<Self, SettingError> {
        let secs = |value: Option<Duration>, setting: &str| {
            value
                .map(|duration| whole_secs(duration, setting))
                .transpose()
        };
        let retry = match retry {
            None => None,
            Some(policy) => {
                if !policy.backoff.is_known() {
                    return Err(SettingError::new(
                        "retry_policy.backoff",
                        "is not a known strategy",
                    ));
                }
                if policy.base_delay > policy.max_delay {
                    return Err(SettingError::new(
                        "retry_policy.base_delay",
                        "must not be above `max_delay`",
                    ));
                }
                let delay = |duration: Duration, setting: &str| {
                    u32::try_from(duration.as_secs() + u64::from(duration.subsec_nanos() > 0))
                        .map_err(|_| SettingError::new(setting, "is too long"))
                };
                Some(RetrySettings {
                    max_retries: policy.max_retries,
                    max_liveness_requeues: RetrySettings::DEFAULT_LIVENESS_REQUEUES,
                    strategy: policy.backoff,
                    base_interval_secs: delay(policy.base_delay, "retry_policy.base_delay")?,
                    max_interval_secs: delay(policy.max_delay, "retry_policy.max_delay")?,
                    jitter_factor: if policy.jitter {
                        REQUEST_JITTER_FACTOR
                    } else {
                        0.0
                    },
                    non_retryable_codes: Vec::new(),
                })
            }
        };
        Ok(Self {
            timeouts: TimeoutSettings {
                queue_secs: secs(timeouts.queue, "timeouts.queue")?,
                assignment_secs: secs(timeouts.assignment, "timeouts.assignment")?,
                execution_secs: secs(timeouts.execution, "timeouts.execution")?,
                heartbeat_secs: None,
                lifetime_secs: secs(timeouts.lifetime, "timeouts.lifetime")?,
            },
            retry,
            priority,
        })
    }
}

/// Checks that a task of this type may be put in this queue.
///
/// # Errors
///
/// Returns `task_type` when the type was removed, and `queue` with the
/// reason otherwise: the queue was removed, it is a dead-letter queue, it
/// is operated by the platform and the type is tenant-owned, or it does
/// not accept the type.
pub fn check_placement(ty: &TaskTypeSettings, queue: &QueueSettings) -> Result<(), SettingError> {
    // The registry keeps what was removed from it and still answers a read
    // of it, so that the tasks of a removed type run to the end. A new
    // task, or one put into a queue again, is another matter.
    if ty.standing == Standing::Removed {
        return Err(SettingError::new(
            "task_type",
            "was removed and takes no new tasks",
        ));
    }
    if queue.standing == Standing::Removed {
        return Err(SettingError::new(
            "queue",
            "was removed and takes no new tasks",
        ));
    }
    if queue.kind != QueueKind::Standard {
        return Err(SettingError::new(
            "queue",
            "is not a queue new tasks can be put in",
        ));
    }
    if ty.tenant_owned && queue.platform_operated {
        return Err(SettingError::new(
            "queue",
            "is operated by the platform and does not take tenant-owned task types",
        ));
    }
    if !queue.accepts(&ty.id) {
        return Err(SettingError::new("queue", "does not accept this task type"));
    }
    Ok(())
}

/// Computes the settings of one task.
///
/// # Errors
///
/// Returns the setting of the **request** that is outside the limits of the
/// task type's class.
pub fn resolve(
    request: &RequestSettings,
    ty: &TaskTypeSettings,
    queue: &QueueSettings,
    config: &TaskEngineConfig,
) -> Result<EffectiveSettings, SettingError> {
    let limits = &config.trust_limits;
    let class = class_limits(limits, ty.tenant_owned);
    check_timeouts(&request.timeouts, class, limits.min_lease_secs, "timeouts")?;
    if let Some(retry) = &request.retry {
        check_retry(retry, class, "retry_policy")?;
    }
    if let Some(priority) = request.priority
        && priority > QueueSettings::MAX_PRIORITY
    {
        return Err(SettingError::new(
            "priority",
            format!("must not be above {}", QueueSettings::MAX_PRIORITY),
        ));
    }

    let set = config.type_override(&ty.id);
    let operator = TimeoutSettings {
        queue_secs: set.timeouts.queue_timeout_secs,
        assignment_secs: set.timeouts.assignment_timeout_secs,
        execution_secs: set.timeouts.execution_timeout_secs,
        heartbeat_secs: set.timeouts.heartbeat_timeout_secs,
        lifetime_secs: set.timeouts.lifetime_timeout_secs,
    };
    // The first three levels were checked; the last two are inherited.
    let own = |pick: fn(&TimeoutSettings) -> Option<u32>| {
        pick(&request.timeouts)
            .or(pick(&operator))
            .or(pick(&ty.timeouts))
    };
    let inherited = |pick: fn(&TimeoutSettings) -> Option<u32>| pick(&queue.timeouts);

    let execution_timeout_secs = own(|t| t.execution_secs).unwrap_or_else(|| {
        inherited(|t| t.execution_secs)
            .unwrap_or(config.default_execution_timeout_secs)
            .min(class.max_execution_timeout_secs)
    });
    let lease_secs = own(|t| t.heartbeat_secs).unwrap_or_else(|| {
        inherited(|t| t.heartbeat_secs)
            .unwrap_or(config.default_lease_duration_secs)
            .min(class.max_lease_secs)
            .max(limits.min_lease_secs)
    });
    let assignment_timeout_secs = own(|t| t.assignment_secs)
        .or(inherited(|t| t.assignment_secs))
        .unwrap_or(config.default_assignment_timeout_secs);
    let lifetime_timeout_secs = own(|t| t.lifetime_secs).or(inherited(|t| t.lifetime_secs));
    let queue_timeout_secs = own(|t| t.queue_secs).or(inherited(|t| t.queue_secs));

    let own_retry = request.retry.as_ref().or(ty.retry.as_ref());
    let mut retry = if let Some(retry) = own_retry {
        retry.clone()
    } else {
        let mut retry = queue.retry.clone().unwrap_or_else(RetrySettings::none);
        retry.max_retries = retry.max_retries.min(class.max_retries);
        retry.max_liveness_requeues = retry.max_liveness_requeues.min(class.max_liveness_requeues);
        retry
    };
    // Zero liveness requeues means "no limit", which is safe only when the
    // lifetime of the task is limited.
    if retry.max_liveness_requeues == 0 && lifetime_timeout_secs.is_none() {
        if own_retry.is_some() {
            return Err(SettingError::new(
                "retry_policy.max_liveness_requeues",
                "may be 0 (no limit) only together with a lifetime timeout",
            ));
        }
        retry.max_liveness_requeues = class.max_liveness_requeues;
    }

    let retention_days = set.retention_days.or(ty.retention_days).unwrap_or_else(|| {
        fewer_days(
            config.retention.global_retention_days,
            class.max_retention_days,
        )
    });
    let registered = set.registered.unwrap_or(ty.registered);
    // Work the engine did not start cannot be started again.
    let worker_lost_ends =
        registered || set.on_worker_lost.or(ty.on_worker_lost) == Some(OnWorkerLost::End);
    let worker_cancel = set.worker_cancel.or(ty.worker_cancel) == Some(WorkerCancel::Allowed);

    Ok(EffectiveSettings {
        queue_timeout_secs,
        assignment_timeout_secs,
        execution_timeout_secs,
        lease_secs,
        lifetime_timeout_secs,
        retry,
        retention_days,
        priority: request.priority.unwrap_or(queue.default_priority),
        registered,
        worker_lost_ends,
        worker_cancel,
    })
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod resolve_tests;

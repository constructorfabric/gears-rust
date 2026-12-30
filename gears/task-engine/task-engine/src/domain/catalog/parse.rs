//! Reading the settings of a registered type or queue.
//!
//! Every function here takes a JSON document that someone else wrote and
//! returns settings the engine may use, or the name of the setting it
//! refuses. Nothing is silently corrected: a value outside the limits makes
//! the whole type or queue unusable, and the error says which value it was.

use serde_json::{Map, Value};
use task_engine_sdk::{BackoffKind, QueueKind, QueueOrder};
use toolkit_macros::domain_model;
use uuid::Uuid;

use super::model::{
    Authority, AuthorityMode, CreatorCheck, EntryTypeSettings, QueueSettings, RetrySettings,
    SettingError, Standing, TaskTypeSettings, TimeoutSettings,
};
use crate::config::{OnWorkerLost, TrustClassLimits, TrustLimitsConfig, WorkerCancel, days_within};

/// Traits of a task type that belong to a later phase. A type that declares
/// one is accepted, and creating its tasks is refused until that phase.
const LATER_PHASE_TRAITS: [&str; 6] = [
    "dedup",
    "supersede",
    "license",
    "global_concurrency_limit",
    "per_tenant_concurrency_limit",
    "max_active_children",
];

/// Traits that are read by a later phase and change nothing before it.
const IGNORED_TRAITS: [&str; 2] = ["progress_flush_interval_secs", "on_subject_removed"];

/// Queue settings that are read by a later phase and change nothing before it.
const IGNORED_QUEUE_SETTINGS: [&str; 6] = [
    "id",
    "description",
    "blacklist_failure_threshold",
    "blacklist_duration_minutes",
    "progress_flush_interval_secs",
    "dead_letter_queue",
];

/// Most error codes in `non_retryable_codes`.
const MAX_NON_RETRYABLE_CODES: usize = 64;
/// Most entries in a queue's `accepted_types`.
const MAX_ACCEPTED_TYPES: usize = 64;

/// A registered task type as the Types Registry gives it.
#[domain_model]
#[derive(Debug, Clone, Copy)]
pub struct TypeDocument<'a> {
    /// GTS identifier.
    pub id: &'a str,
    /// Registry reference.
    pub uuid: Uuid,
    /// Schema revision.
    pub revision: &'a str,
    /// Whether a tenant owns it.
    pub tenant_owned: bool,
    /// The JSON schema.
    pub schema: &'a Value,
    /// The effective traits (the values of `x-gts-traits`).
    pub traits: &'a Value,
}

/// The limits of the class a type belongs to.
#[must_use]
pub fn class_limits(limits: &TrustLimitsConfig, tenant_owned: bool) -> &TrustClassLimits {
    if tenant_owned {
        &limits.tenant_owned
    } else {
        &limits.global
    }
}

fn object<'a>(value: &'a Value, setting: &str) -> Result<&'a Map<String, Value>, SettingError> {
    value
        .as_object()
        .ok_or_else(|| SettingError::new(setting, "must be an object"))
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

/// An optional non-negative integer that fits `u32`. `null` counts as absent.
fn opt_u32(map: &Map<String, Value>, key: &str, prefix: &str) -> Result<Option<u32>, SettingError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| SettingError::new(join(prefix, key), "must be a non-negative integer")),
    }
}

fn opt_str<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    prefix: &str,
) -> Result<Option<&'a str>, SettingError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(SettingError::new(join(prefix, key), "must be a string")),
    }
}

fn refuse_unknown(
    map: &Map<String, Value>,
    known: &[&str],
    prefix: &str,
) -> Result<(), SettingError> {
    match map.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(SettingError::new(
            join(prefix, key),
            "is not a known setting",
        )),
        None => Ok(()),
    }
}

/// Reads a `timeouts` object. Every value that is set must be at least 1.
///
/// # Errors
///
/// Returns the setting that is not a positive integer or is not known.
pub fn parse_timeouts(
    value: Option<&Value>,
    prefix: &str,
) -> Result<TimeoutSettings, SettingError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(TimeoutSettings::default());
    };
    let map = object(value, prefix)?;
    let keys = [
        "queue_timeout_secs",
        "assignment_timeout_secs",
        "execution_timeout_secs",
        "heartbeat_timeout_secs",
        "lifetime_timeout_secs",
    ];
    refuse_unknown(map, &keys, prefix)?;
    let mut read = [None; 5];
    for (slot, key) in read.iter_mut().zip(keys) {
        *slot = opt_u32(map, key, prefix)?;
        if *slot == Some(0) {
            return Err(SettingError::new(join(prefix, key), "must be at least 1"));
        }
    }
    let [
        queue_secs,
        assignment_secs,
        execution_secs,
        heartbeat_secs,
        lifetime_secs,
    ] = read;
    Ok(TimeoutSettings {
        queue_secs,
        assignment_secs,
        execution_secs,
        heartbeat_secs,
        lifetime_secs,
    })
}

/// Reads a `retry_policy` object.
///
/// # Errors
///
/// Returns the setting that is missing, malformed or not known.
pub fn parse_retry(
    value: Option<&Value>,
    prefix: &str,
) -> Result<Option<RetrySettings>, SettingError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let map = object(value, prefix)?;
    refuse_unknown(
        map,
        &[
            "max_retries",
            "max_liveness_requeues",
            "strategy",
            "base_interval_secs",
            "max_interval_secs",
            "jitter_factor",
            "non_retryable_codes",
        ],
        prefix,
    )?;
    let required = |key: &str| {
        opt_u32(map, key, prefix)?
            .ok_or_else(|| SettingError::new(join(prefix, key), "is required"))
    };
    let max_retries = required("max_retries")?;
    let base_interval_secs = required("base_interval_secs")?;
    let max_interval_secs = required("max_interval_secs")?;
    let strategy = opt_str(map, "strategy", prefix)?
        .map(BackoffKind::parse)
        .filter(|strategy| strategy.is_known())
        .ok_or_else(|| {
            SettingError::new(
                join(prefix, "strategy"),
                "must be fixed, linear or exponential",
            )
        })?;
    if base_interval_secs > max_interval_secs {
        return Err(SettingError::new(
            join(prefix, "base_interval_secs"),
            "must not be above `max_interval_secs`",
        ));
    }
    let jitter_factor = match map.get("jitter_factor") {
        None | Some(Value::Null) => 0.0,
        Some(value) => value
            .as_f64()
            .filter(|factor| (0.0..=1.0).contains(factor))
            .ok_or_else(|| {
                SettingError::new(join(prefix, "jitter_factor"), "must be between 0 and 1")
            })?,
    };
    let non_retryable_codes = string_list(
        map.get("non_retryable_codes"),
        &join(prefix, "non_retryable_codes"),
        MAX_NON_RETRYABLE_CODES,
    )?;
    Ok(Some(RetrySettings {
        max_retries,
        max_liveness_requeues: opt_u32(map, "max_liveness_requeues", prefix)?
            .unwrap_or(RetrySettings::DEFAULT_LIVENESS_REQUEUES),
        strategy,
        base_interval_secs,
        max_interval_secs,
        jitter_factor,
        non_retryable_codes,
    }))
}

fn string_list(
    value: Option<&Value>,
    setting: &str,
    max: usize,
) -> Result<Vec<String>, SettingError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| SettingError::new(setting, "must be an array of strings"))?;
    if items.len() > max {
        return Err(SettingError::new(
            setting,
            format!("must not have more than {max} items"),
        ));
    }
    items
        .iter()
        .map(|item| {
            item.as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| SettingError::new(setting, "must be an array of non-empty strings"))
        })
        .collect()
}

/// Checks timeouts that a type, a queue or a request **sets itself** against
/// the limits of a class.
///
/// # Errors
///
/// Returns the timeout that is outside the limits.
pub fn check_timeouts(
    timeouts: &TimeoutSettings,
    class: &TrustClassLimits,
    min_lease_secs: u32,
    prefix: &str,
) -> Result<(), SettingError> {
    if let Some(secs) = timeouts.execution_secs
        && secs > class.max_execution_timeout_secs
    {
        return Err(SettingError::new(
            join(prefix, "execution_timeout_secs"),
            format!("must not be above {}", class.max_execution_timeout_secs),
        ));
    }
    if let Some(secs) = timeouts.heartbeat_secs
        && secs < min_lease_secs
    {
        return Err(SettingError::new(
            join(prefix, "heartbeat_timeout_secs"),
            format!("must not be below {min_lease_secs}"),
        ));
    }
    if let Some(secs) = timeouts.heartbeat_secs
        && secs > class.max_lease_secs
    {
        return Err(SettingError::new(
            join(prefix, "heartbeat_timeout_secs"),
            format!("must not be above {}", class.max_lease_secs),
        ));
    }
    Ok(())
}

/// Checks a retry policy that a type, a queue or a request **sets itself**
/// against the limits of a class.
///
/// # Errors
///
/// Returns the retry setting that is outside the limits.
pub fn check_retry(
    retry: &RetrySettings,
    class: &TrustClassLimits,
    prefix: &str,
) -> Result<(), SettingError> {
    if retry.max_retries > class.max_retries {
        return Err(SettingError::new(
            join(prefix, "max_retries"),
            format!("must not be above {}", class.max_retries),
        ));
    }
    if retry.max_liveness_requeues > class.max_liveness_requeues {
        return Err(SettingError::new(
            join(prefix, "max_liveness_requeues"),
            format!("must not be above {}", class.max_liveness_requeues),
        ));
    }
    Ok(())
}

fn parse_authority(
    value: Option<&Value>,
    tenant_owned: bool,
    limits: &TrustLimitsConfig,
) -> Result<Authority, SettingError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Authority::default());
    };
    let prefix = "authority";
    let map = object(value, prefix)?;
    refuse_unknown(
        map,
        &["mode", "checks", "max_verification_age_secs"],
        prefix,
    )?;
    let mode = match opt_str(map, "mode", prefix)? {
        None | Some("creator_verified") => AuthorityMode::CreatorVerified,
        Some("worker") if tenant_owned => {
            return Err(SettingError::new(
                "authority.mode",
                "must not be `worker` for a tenant-owned type",
            ));
        }
        Some("worker") => AuthorityMode::Worker,
        Some(_) => {
            return Err(SettingError::new(
                "authority.mode",
                "must be creator_verified or worker",
            ));
        }
    };
    let mut checks = Vec::new();
    if let Some(items) = map.get("checks").filter(|v| !v.is_null()) {
        let items = items
            .as_array()
            .ok_or_else(|| SettingError::new("authority.checks", "must be an array"))?;
        let max = usize::try_from(limits.max_creator_checks).unwrap_or(usize::MAX);
        if items.len() > max {
            return Err(SettingError::new(
                "authority.checks",
                format!("must not have more than {max} checks"),
            ));
        }
        for (index, item) in items.iter().enumerate() {
            let item_prefix = format!("authority.checks[{index}]");
            let check = object(item, &item_prefix)?;
            refuse_unknown(check, &["source", "resource_type", "action"], &item_prefix)?;
            let text = |key: &str| {
                opt_str(check, key, &item_prefix)?
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| SettingError::new(join(&item_prefix, key), "is required"))
            };
            checks.push(CreatorCheck {
                source: text("source")?,
                resource_type: text("resource_type")?,
                action: text("action")?,
            });
        }
    }
    let max_verification_age_secs = opt_u32(map, "max_verification_age_secs", prefix)?;
    let class = class_limits(limits, tenant_owned);
    if let Some(age) = max_verification_age_secs
        && (age == 0 || age > class.max_verification_age_secs)
    {
        return Err(SettingError::new(
            "authority.max_verification_age_secs",
            format!("must be between 1 and {}", class.max_verification_age_secs),
        ));
    }
    Ok(Authority {
        mode,
        checks,
        max_verification_age_secs,
    })
}

/// Reads a registered task type.
///
/// # Errors
///
/// Returns the first setting of the type that is malformed, not known, or
/// outside the limits of the type's class. Such a type cannot be used.
pub fn parse_task_type(
    doc: &TypeDocument<'_>,
    limits: &TrustLimitsConfig,
) -> Result<TaskTypeSettings, SettingError> {
    if !doc.schema.is_object() {
        return Err(SettingError::new("schema", "must be an object"));
    }
    let empty = Map::new();
    let traits = if doc.traits.is_null() {
        &empty
    } else {
        object(doc.traits, "traits")?
    };
    let mut known = vec![
        "authority",
        "default_queue",
        "timeouts",
        "retry_policy",
        "retention_days",
        "progress_events",
        "registered",
        "on_worker_lost",
        "worker_cancel",
    ];
    known.extend(LATER_PHASE_TRAITS);
    known.extend(IGNORED_TRAITS);
    refuse_unknown(traits, &known, "")?;

    let class = class_limits(limits, doc.tenant_owned);
    let timeouts = parse_timeouts(traits.get("timeouts"), "timeouts")?;
    check_timeouts(&timeouts, class, limits.min_lease_secs, "timeouts")?;
    let retry = parse_retry(traits.get("retry_policy"), "retry_policy")?;
    if let Some(retry) = &retry {
        check_retry(retry, class, "retry_policy")?;
    }
    let retention_days = opt_u32(traits, "retention_days", "")?;
    if let Some(days) = retention_days
        && !days_within(days, class.max_retention_days)
    {
        return Err(SettingError::new(
            "retention_days",
            format!("must be between 1 and {}", class.max_retention_days),
        ));
    }
    let registered = match traits.get("registered") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(registered)) => *registered,
        Some(_) => return Err(SettingError::new("registered", "must be true or false")),
    };
    let on_worker_lost = match opt_str(traits, "on_worker_lost", "")? {
        None => None,
        Some("requeue") => Some(OnWorkerLost::Requeue),
        Some("end") => Some(OnWorkerLost::End),
        Some(_) => {
            return Err(SettingError::new(
                "on_worker_lost",
                "must be requeue or end",
            ));
        }
    };
    // `registered` with `requeue` is not refused: the registry fills in the
    // default of a trait the type did not set, so the two cannot be told
    // apart here. A registered task always ends (see `resolve`).
    let worker_cancel = match opt_str(traits, "worker_cancel", "")? {
        None => None,
        Some("forbidden") => Some(WorkerCancel::Forbidden),
        Some("allowed") => Some(WorkerCancel::Allowed),
        Some(_) => {
            return Err(SettingError::new(
                "worker_cancel",
                "must be forbidden or allowed",
            ));
        }
    };

    let mut later_phase_traits: Vec<&'static str> = LATER_PHASE_TRAITS
        .into_iter()
        .filter(|name| traits.get(*name).is_some_and(|value| !value.is_null()))
        .collect();
    match opt_str(traits, "progress_events", "")? {
        None | Some("none") => {}
        Some("milestones" | "all") => later_phase_traits.push("progress_events"),
        Some(_) => {
            return Err(SettingError::new(
                "progress_events",
                "must be none, milestones or all",
            ));
        }
    }

    Ok(TaskTypeSettings {
        id: doc.id.to_owned(),
        uuid: doc.uuid,
        revision: doc.revision.to_owned(),
        tenant_owned: doc.tenant_owned,
        schema: doc.schema.clone(),
        timeouts,
        retry,
        default_queue: opt_str(traits, "default_queue", "")?.map(str::to_owned),
        retention_days,
        registered,
        on_worker_lost,
        worker_cancel,
        authority: parse_authority(traits.get("authority"), doc.tenant_owned, limits)?,
        later_phase_traits,
        standing: Standing::Active,
    })
}

/// Reads a registered queue. Queues are platform-owned, so the limits of
/// platform-owned types apply.
///
/// # Errors
///
/// Returns the first setting of the queue that is malformed, not known, or
/// outside the limits. Such a queue refuses new tasks.
pub fn parse_queue(
    id: &str,
    uuid: Uuid,
    body: &Value,
    limits: &TrustLimitsConfig,
) -> Result<QueueSettings, SettingError> {
    let map = object(body, "queue")?;
    let mut known = vec![
        "kind",
        "global_concurrency_limit",
        "per_tenant_concurrency_limit",
        "default_priority",
        "timeouts",
        "retry_policy",
        "queue_max_queue_depth",
        "progress_events",
        "tenant_fairness",
        "operated_by",
        "accepted_types",
    ];
    known.extend(IGNORED_QUEUE_SETTINGS);
    refuse_unknown(map, &known, "")?;

    let kind = match opt_str(map, "kind", "")? {
        None | Some("dispatch") => QueueKind::Standard,
        Some("dead_letter") => QueueKind::DeadLetter,
        Some(_) => return Err(SettingError::new("kind", "must be dispatch or dead_letter")),
    };
    let order = match opt_str(map, "tenant_fairness", "")? {
        None | Some("round_robin") => QueueOrder::RoundRobin,
        Some("fifo") => QueueOrder::Fifo,
        Some(_) => {
            return Err(SettingError::new(
                "tenant_fairness",
                "must be round_robin or fifo",
            ));
        }
    };
    let platform_operated = match opt_str(map, "operated_by", "")? {
        None | Some("tenant") => false,
        Some("platform") => true,
        Some(_) => {
            return Err(SettingError::new(
                "operated_by",
                "must be tenant or platform",
            ));
        }
    };
    let default_priority =
        opt_u32(map, "default_priority", "")?.unwrap_or(QueueSettings::DEFAULT_PRIORITY);
    if default_priority > QueueSettings::MAX_PRIORITY {
        return Err(SettingError::new(
            "default_priority",
            format!("must not be above {}", QueueSettings::MAX_PRIORITY),
        ));
    }
    let timeouts = parse_timeouts(map.get("timeouts"), "timeouts")?;
    check_timeouts(&timeouts, &limits.global, limits.min_lease_secs, "timeouts")?;
    let retry = parse_retry(map.get("retry_policy"), "retry_policy")?;
    if let Some(retry) = &retry {
        check_retry(retry, &limits.global, "retry_policy")?;
    }
    let max_queue_depth = match map.get("queue_max_queue_depth") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or_else(|| {
            SettingError::new("queue_max_queue_depth", "must be a non-negative integer")
        })?),
    };
    // A limit of 0 means "no limit" for concurrency.
    let limit = |key: &str| Ok::<_, SettingError>(opt_u32(map, key, "")?.filter(|n| *n > 0));

    Ok(QueueSettings {
        id: id.to_owned(),
        uuid,
        kind,
        order,
        platform_operated,
        global_concurrency_limit: limit("global_concurrency_limit")?,
        per_tenant_concurrency_limit: limit("per_tenant_concurrency_limit")?,
        default_priority,
        timeouts,
        retry,
        max_queue_depth,
        accepted_types: string_list(
            map.get("accepted_types"),
            "accepted_types",
            MAX_ACCEPTED_TYPES,
        )?,
        standing: Standing::Active,
    })
}

/// Reads a registered entry type.
///
/// # Errors
///
/// Returns an error when the schema is not an object.
pub fn parse_entry_type(
    id: &str,
    uuid: Uuid,
    schema: &Value,
) -> Result<EntryTypeSettings, SettingError> {
    if !schema.is_object() {
        return Err(SettingError::new("schema", "must be an object"));
    }
    Ok(EntryTypeSettings {
        id: id.to_owned(),
        uuid,
        schema: schema.clone(),
    })
}

#[cfg(test)]
#[path = "parse_tests.rs"]
mod parse_tests;

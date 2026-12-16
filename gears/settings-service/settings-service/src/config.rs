//! Deployment-owned bootstrap configuration for the settings-service gear.
//!
//! # Why this struct has no `Default`
//!
//! Every other gear in this repo reads its configuration with
//! `ctx.config_or_default()`, backed by a `Default` impl. This one deliberately
//! does not, and the difference is the point.
//!
//! This service is where the platform's settings live. If it started with an
//! invented value for how it verifies step-up credentials, the failure would not
//! look like a failure — the gear would come up healthy and enforce the wrong
//! thing. Bootstrap values are deployment-owned and are never themselves managed
//! settings, so there is no scope to resolve them from and nothing to fall back
//! to. An absent required value is a deployment error, and the gear says so at
//! startup rather than serving traffic on a guess.
//!
//! Fields that carry a value fixed by the design, rather than by the deployment,
//! may default — [`SettingsServiceConfig::cache_ttl_seconds`] and
//! [`SettingsServiceConfig::publish_timeout_seconds`] are those.
//!
//! # Step-up configuration
//!
//! Step-up is gated per declaration (`requires_step_up`, default required —
//! `cpt-cf-settings-service-fr-service-writes`) and enforced on interactive writes
//! (`cpt-cf-settings-service-fr-authn-role-gating`). DESIGN.md §4.2 *Value
//! Writer* fixes the R1 check: the presented token is validated by the
//! platform's `AuthN` resolver as every session token is, its `sub` must match
//! the session, its `auth_time` must fall within the freshness window, and its
//! `acr`/`amr` must meet the required assurance. The [`StepUpConfig`] section
//! therefore carries **policy only** — the window, which
//! `cpt-cf-settings-service-fr-validate-before-set` makes deployment-configured
//! and DESIGN caps at five minutes, and the optional pins — and names no
//! identity provider: the platform already owns the trusted path to it. Every
//! field has a default, so the section may be omitted; the verifier is bound
//! either way, and there is no bypass to configure.

use serde::Deserialize;
use toolkit::clients_config::{ClientWiring, provided_wiring};
use toolkit::config::ConfigProvider;

/// The cache backstop that bounds staleness when an invalidation broadcast is
/// missed. Fixed by DESIGN.md §4.2 *Cache & Invalidation*, not by the operator.
const DEFAULT_CACHE_TTL_SECONDS: u64 = 30;
const DEFAULT_AUDIT_RETENTION_DAYS: u32 = 365;
/// How long a request waits for the broker to accept its `cache_invalidate`
/// broadcast.
const DEFAULT_PUBLISH_TIMEOUT_SECONDS: u64 = 2;
/// The longest a deployment may make a request wait on the broker.
pub const PUBLISH_TIMEOUT_CEILING_SECONDS: u64 = 10;

/// The ceiling of `mutation_lock_wait_seconds`: one hour.
pub const MUTATION_LOCK_WAIT_CEILING_SECONDS: u64 = 3_600;

/// The ceiling of `redeliver_interval_seconds`: half a day, the largest
/// interval for which a valid `activation_report_timeout_seconds` — at least
/// two intervals and at most a day — always exists.
pub const REDELIVER_INTERVAL_CEILING_SECONDS: u64 = 43_200;

/// The ceiling of `activation_report_timeout_seconds`: one day.
pub const REPORT_TIMEOUT_CEILING_SECONDS: u64 = 86_400;
/// How long a mutation waits for its key's mutation lock before it answers
/// `Unavailable`.
const DEFAULT_MUTATION_LOCK_WAIT_SECONDS: u64 = 10;
/// How often the delivery loop ticks, and how long an `awaiting` activation
/// state waits after its last notification before it is published again.
const DEFAULT_REDELIVER_INTERVAL_SECONDS: u64 = 30;

/// Bootstrap configuration, read once at gear init.
///
/// `deny_unknown_fields` is deliberate: a mistyped key in a deployment file
/// would otherwise be silently ignored, leaving the operator believing they had
/// configured something they had not.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsServiceConfig {
    /// Upper bound on how long a cached effective value may be served after a
    /// missed invalidation broadcast, in seconds.
    ///
    /// Defaults to 30, which is also the ceiling: the backstop is the
    /// design's, so a deployment may shorten it and never widen it, and init
    /// refuses a longer value as it refuses a zero. A default is a real answer
    /// here instead of a guess.
    #[serde(default = "default_cache_ttl_seconds")]
    pub cache_ttl_seconds: u64,

    /// The most cached effective entries one instance holds — the design's
    /// sizing anchor for the hot working set, not the cross-product of
    /// settings and tenants. At capacity the entries nearest to expiry are
    /// evicted first. Defaults to 500,000; a zero is refused at init.
    #[serde(default = "default_cache_max_entries")]
    pub cache_max_entries: usize,

    /// The longest a request waits for the broker to accept its
    /// `cache_invalidate` broadcast, in seconds.
    ///
    /// Defaults to 2; init refuses a zero, which would time every publish out,
    /// and anything above 10, which would let a slow broker stall the request.
    /// A request pays this at most once: after the first refusal or timeout its
    /// remaining broadcasts are skipped.
    #[serde(default = "default_publish_timeout_seconds")]
    pub publish_timeout_seconds: u64,

    /// The longest a mutation of one setting key — a value write, a restriction
    /// change, a subscription registration or unsubscribe — waits for the key's
    /// mutation lock, in seconds; a wait that runs out answers `Unavailable`
    /// with nothing stored. In a batch the wait is further capped by the
    /// remainder of the batch route's request deadline, the fixed 30 s of
    /// `infra::value_writes::REQUEST_DEADLINE`, which the route declares to
    /// the gateway: the gateway's own setting is another gear's configuration
    /// and is not visible here.
    ///
    /// Defaults to 10; init refuses a zero, which would fail every mutation
    /// that meets another, and a value above 3600 (an hour). A budget above
    /// the platform's request deadline is accepted and is a misconfiguration:
    /// the batch cap enforces the deadline and a single-value request would be
    /// cut by its caller first.
    #[serde(default = "default_mutation_lock_wait_seconds")]
    pub mutation_lock_wait_seconds: u64,

    /// How often the activation delivery loop ticks, in seconds, and how long an
    /// `awaiting` activation state waits after its last notification before it
    /// is published again.
    ///
    /// Defaults to 30; init refuses a zero, which would republish every state
    /// on every tick without pause, and a value above 43200 (half a day), under
    /// which a valid `activation_report_timeout_seconds` always exists. The
    /// first pass runs at start, then one every interval.
    #[serde(default = "default_redeliver_interval_seconds")]
    pub redeliver_interval_seconds: u64,

    /// The report timeout, in seconds: how long, counted in deliveries the
    /// broker accepted rather than in wall time, the delivery loop keeps
    /// re-publishing an `awaiting` state before it calls the state's instance
    /// silent. Converted once to `K = ceil(activation_report_timeout_seconds /
    /// redeliver_interval_seconds)` accepted deliveries, `20` at the defaults.
    ///
    /// Defaults to 600; init refuses a value below two intervals, which would
    /// give an instance fewer than two deliveries before it is called silent,
    /// and one above 86400 (a day).
    #[serde(default = "default_activation_report_timeout_seconds")]
    pub activation_report_timeout_seconds: u64,

    /// How long an audit record without an explicit `retain_until` stays in the
    /// online window. Twelve months by default, and never configurable below
    /// that: init refuses a shorter value.
    #[serde(default = "default_audit_retention_days")]
    pub audit_retention_days: u32,

    /// The step-up policy. Absent, the defaults: a five-minute window, no
    /// pins, no assurance requirement — the verifier is bound either way.
    #[serde(default)]
    pub step_up: StepUpConfig,
}

/// The contract keys this gear binds in process, named as `ToolKit` names them:
/// the SDK trait in snake case.
pub const IN_PROCESS_CONTRACTS: [&str; 2] =
    ["settings_reader_client", "settings_contribution_client"];

impl SettingsServiceConfig {
    /// Refuse a `publish_timeout_seconds` outside `1..=10`.
    ///
    /// # Errors
    /// Names the field, the value and the bounds.
    pub fn check_publish_timeout(&self) -> Result<(), String> {
        if (1..=PUBLISH_TIMEOUT_CEILING_SECONDS).contains(&self.publish_timeout_seconds) {
            return Ok(());
        }
        Err(format!(
            "publish_timeout_seconds is {} but must be between 1 and {PUBLISH_TIMEOUT_CEILING_SECONDS}, \
             the bound on how long a request waits for the broker to accept its cache broadcast",
            self.publish_timeout_seconds
        ))
    }

    /// Refuse a `mutation_lock_wait_seconds` outside `1..=3600`.
    ///
    /// # Errors
    /// Names the field and the reason.
    pub fn check_mutation_lock_wait(&self) -> Result<(), String> {
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-2
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-3
        // A budget above the platform request deadline is accepted: the batch
        // cap by the remainder of the deadline enforces the deadline.
        if (1..=MUTATION_LOCK_WAIT_CEILING_SECONDS).contains(&self.mutation_lock_wait_seconds) {
            return Ok(());
        }
        Err(format!(
            "mutation_lock_wait_seconds is {} but must be between 1 and \
             {MUTATION_LOCK_WAIT_CEILING_SECONDS}: it is how long a mutation waits for its key's \
             lock, a zero would fail every mutation that meets another and a value above the \
             ceiling is no bound at all",
            self.mutation_lock_wait_seconds
        ))
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-3
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-2
    }

    /// Refuse a `redeliver_interval_seconds` outside `1..=43200`.
    ///
    /// # Errors
    /// Names the field and the reason.
    pub fn check_redeliver_interval(&self) -> Result<(), String> {
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-1
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-3
        if (1..=REDELIVER_INTERVAL_CEILING_SECONDS).contains(&self.redeliver_interval_seconds) {
            return Ok(());
        }
        Err(format!(
            "redeliver_interval_seconds is {} but must be between 1 and \
             {REDELIVER_INTERVAL_CEILING_SECONDS}: it is the delivery loop's tick and the wait \
             before a state is published again, a zero would republish without pause and a value \
             above the ceiling leaves no report timeout of at least two intervals within a day",
            self.redeliver_interval_seconds
        ))
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-3
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-1
    }

    /// Refuse an `activation_report_timeout_seconds` below two
    /// `redeliver_interval_seconds` or above `86400`.
    ///
    /// # Errors
    /// Names the field, the value and the bounds.
    pub fn check_report_timeout(&self) -> Result<(), String> {
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-20
        let floor = self.redeliver_interval_seconds.saturating_mul(2);
        if (floor..=REPORT_TIMEOUT_CEILING_SECONDS)
            .contains(&self.activation_report_timeout_seconds)
        {
            return Ok(());
        }
        Err(format!(
            "activation_report_timeout_seconds is {} but must be between {floor} (twice \
             redeliver_interval_seconds) and {REPORT_TIMEOUT_CEILING_SECONDS}: it is how long the \
             delivery loop waits for a report, counted in accepted deliveries, and below two \
             intervals an instance would be called silent before its second delivery",
            self.activation_report_timeout_seconds
        ))
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-20
    }
}

/// Refuse a remote binding for either of this gear's SDK traits, read from
/// `gears.<gear>.clients.provides.<contract>`.
///
/// R1 is Embedded-only and publishes no remote contract for them, so a
/// configuration asking for one is a boot failure rather than a silent hole.
///
/// # Errors
/// Names the contract and the transport asked for, or the config error.
// @cpt-dod:cpt-cf-settings-service-dod-value-resolution-reader-binding:p1
// @cpt-dod:cpt-cf-settings-service-dod-module-contributions-trust:p1
pub fn check_in_process_bindings(cfg: &dyn ConfigProvider, gear: &str) -> Result<(), String> {
    for contract in IN_PROCESS_CONTRACTS {
        let transport = match provided_wiring(cfg, gear, contract).map_err(|e| e.to_string())? {
            ClientWiring::Local => continue,
            ClientWiring::Rest { .. } => "rest",
            ClientWiring::Grpc { .. } => "grpc",
        };
        return Err(format!(
            "clients.provides.{contract} asks for `{transport}`, but this release binds that \
             trait in process and publishes no remote contract for it; remove the entry or set \
             transport `local`"
        ));
    }
    Ok(())
}

/// The step-up policy: what a fresh re-authentication must satisfy.
///
/// The token itself is validated by the platform's `AuthN` resolver, so nothing
/// here names an identity provider or a key set. `deny_unknown_fields` is what
/// makes a deployment file still carrying the retired `jwks_uri` fail to load
/// rather than be silently ignored: it names the one value that no longer
/// exists.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StepUpConfig {
    /// The freshness window for `auth_time`, in seconds. Five minutes by
    /// default and never above it: init refuses a longer window.
    pub max_age_seconds: u64,

    /// The issuer the token must carry, when the deployment pins one; the
    /// resolver has its own opinion of the issuer, this one is additional.
    /// A blank pin is refused at init: no token could carry it.
    pub issuer: Option<String>,

    /// The audience the token must carry, when the deployment pins one. A
    /// blank pin is refused at init.
    pub audience: Option<String>,

    /// Authentication context class references that satisfy the requirement,
    /// compared exactly. Each entry is one token of 1 to 255 visible ASCII
    /// characters — no space, no control character — listed once, at most 32
    /// of them; anything else is refused at init, since no claim could equal
    /// it or the challenge could not carry it.
    pub acr_values: Vec<String>,

    /// Authentication methods that satisfy the requirement, compared exactly,
    /// under the same rule as `acr_values`.
    pub amr_values: Vec<String>,
}

const DEFAULT_STEP_UP_MAX_AGE_SECONDS: u64 = 300;

impl Default for StepUpConfig {
    fn default() -> Self {
        Self {
            max_age_seconds: DEFAULT_STEP_UP_MAX_AGE_SECONDS,
            issuer: None,
            audience: None,
            acr_values: Vec::new(),
            amr_values: Vec::new(),
        }
    }
}

const fn default_cache_ttl_seconds() -> u64 {
    DEFAULT_CACHE_TTL_SECONDS
}

const fn default_publish_timeout_seconds() -> u64 {
    DEFAULT_PUBLISH_TIMEOUT_SECONDS
}

const fn default_mutation_lock_wait_seconds() -> u64 {
    DEFAULT_MUTATION_LOCK_WAIT_SECONDS
}

const fn default_redeliver_interval_seconds() -> u64 {
    DEFAULT_REDELIVER_INTERVAL_SECONDS
}

const fn default_activation_report_timeout_seconds() -> u64 {
    crate::domain::activation::DEFAULT_REPORT_TIMEOUT_SECONDS
}

const fn default_cache_max_entries() -> usize {
    crate::domain::resolution::EffectiveCache::DEFAULT_MAX_ENTRIES
}

const fn default_audit_retention_days() -> u32 {
    DEFAULT_AUDIT_RETENTION_DAYS
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod config_tests;

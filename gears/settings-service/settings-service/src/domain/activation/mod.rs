// @cpt-dod:cpt-cf-settings-service-dod-consumer-activation-schema:p1
//! Consumer activation, the state half: subscriptions, the key's mutation
//! lock, and the activation state a change records in its own transaction.
//!
//! A consuming gear subscribes per exact key and tenant, to that tenant alone
//! or to it and the tenants below it ([`SubscriptionMode`]). Every value
//! change then records, inside its transaction and under the key's mutation
//! lock, one `awaiting` activation state per subscription it affects: the
//! expected value at the tenant the state is answered for, in the canonical
//! encoding (a salted hash for a `secret`-trait setting), and the change's
//! audit record id as `change_ref`. That tenant is the subscription's own,
//! except for a subtree subscription and a change written below its tenant,
//! whose state is at the written tenant. Delivery and the consumer's report
//! are other halves of the feature.

pub mod attachment;
pub mod canonical;
pub mod notifier;
pub mod publisher;
pub mod read;
pub mod recorder;
pub mod subscriptions;

use std::time::Duration;

use async_trait::async_trait;
use secrecy::SecretString;
pub use settings_service_sdk::SubscriptionMode;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::metric_labels::{EvictionResult, ReportOutcome, SignalEvent};

pub use canonical::{
    CanonicalError, ExpectedValue, SECRET_HASH_DOMAIN, canonical_json, plaintext_text, secret_hash,
};
pub use notifier::{
    ActivationCounts, ActivationNotifier, BuiltNotification, DEFAULT_REPORT_TIMEOUT_SECONDS,
    DueRow, NotificationGateway, NotificationPublisher, NotificationStore, NotifiedChange,
    SILENT_FORGET, SILENT_FORGET_SECONDS, ScanLock, Silenced, Tick, deliveries_within,
};
pub use publisher::{ActivationInput, ActivationPublisher, Qualified, RecordedChange};
pub use read::{
    ActivationEntry, ActivationItem, ActivationRead, ActivationRow, ChangeOutcome, build_items,
};
pub use recorder::{ActivationRecorder, BackResponse, ReportResult};
pub use subscriptions::{
    ActivationRepository, Admission, MAX_INSTANCES_PER_SUBSCRIPTION, NoActivation, ReadGate,
    Registration, SubscriptionManager, covers, instance_label, require_instance_id, unsubscribing,
};

/// The status of one activation state.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationStatus {
    /// The consumer has not reported on the current expectation.
    Awaiting,
    /// The consumer reported the expected value.
    Succeeded,
    /// The consumer reported a failure, or a different value.
    Failed,
    /// The delivery loop had `K` publications of the current change accepted
    /// without a report: not re-published, not terminal — a late report
    /// settles it, a re-entry of its instance re-arms it to `awaiting`.
    Silent,
}

impl ActivationStatus {
    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Awaiting => "awaiting",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Silent => "silent",
        }
    }

    /// From the stored spelling.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "awaiting" => Some(Self::Awaiting),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "silent" => Some(Self::Silent),
            _ => None,
        }
    }
}

/// The identity of one consumer instance's subscription, and of one of its
/// activation states: `(subscriber, instance_id, key, tenant)`, the key of
/// `uq_sub_subscriber_instance_key_tenant` and of `uq_activation_state`.
///
/// Naming a subscription, `tenant` is the subscription's; naming a state, it
/// is the tenant the state is answered for. The two are one for a subscription
/// to a single tenant, and differ for a subtree subscription's state of a
/// change written below its tenant ([`ActivationState::subscription_key`]).
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InstanceKey {
    /// The consumer identity.
    pub subscriber: String,
    /// The consumer instance — one process of the subscriber.
    pub instance_id: Uuid,
    /// The exact setting key.
    pub key: String,
    /// The tenant, a bare lowercase UUID string.
    pub tenant: String,
}

/// One consumer instance's registration for one setting at one tenant.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// Subscription id (`UUIDv7`).
    pub id: Uuid,
    /// The consumer identity that registered it.
    pub subscriber: String,
    /// The consumer instance — one process of the subscriber.
    pub instance_id: Uuid,
    /// The instance's informational label, at most 128 characters.
    pub instance_label: Option<String>,
    /// The exact setting key.
    pub key: String,
    /// The tenant, a bare lowercase UUID string.
    pub tenant: String,
    /// What the subscription covers: its tenant, or its tenant and the tenants
    /// below it.
    pub mode: SubscriptionMode,
    /// When the instance was first called silent for the key and tenant;
    /// absent while it is not silent.
    pub silent_since: Option<time::OffsetDateTime>,
    /// When it was registered: the registration cap evicts the oldest first.
    pub created_at: time::OffsetDateTime,
}

impl Subscription {
    /// The subscription's identity.
    #[must_use]
    pub fn instance_key(&self) -> InstanceKey {
        InstanceKey {
            subscriber: self.subscriber.clone(),
            instance_id: self.instance_id,
            key: self.key.clone(),
            tenant: self.tenant.clone(),
        }
    }
}

/// What one instance's subscription is expected to apply, and what it
/// reported.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationState {
    /// The consumer identity that owes a report.
    pub subscriber: String,
    /// The consumer instance that owes it.
    pub instance_id: Uuid,
    /// The setting key.
    pub key: String,
    /// The tenant the state is answered for, a bare lowercase UUID string: the
    /// subscription's own, or the tenant below it a change was written at.
    pub tenant: String,
    /// The tenant of the subscription the state belongs to.
    pub subscription_tenant: String,
    /// The change that set the current expectation: its audit record's id.
    pub change_ref: Uuid,
    /// When that change wrote the row — the database's clock — and the
    /// baseline of the report latency; touched by nothing else.
    pub changed_at: time::OffsetDateTime,
    /// The expected value, canonical or hashed.
    pub expected_value: String,
    /// Where the state stands.
    pub status: ActivationStatus,
    /// Publications of the current `change_ref` the broker accepted for the
    /// row while it was due.
    pub deliveries: u32,
    /// When the delivery loop called the row silent; kept when a late report
    /// settles it.
    pub silent_since: Option<time::OffsetDateTime>,
    /// The reported value.
    pub applied_value: Option<String>,
    /// The consumer's failure detail.
    pub detail: Option<String>,
    /// When the settling report arrived.
    pub reported_at: Option<time::OffsetDateTime>,
    /// When the state was last published in a notification.
    pub last_notified_at: Option<time::OffsetDateTime>,
    /// The last write by a change, a report, a call of silence or a re-arm.
    pub updated_at: time::OffsetDateTime,
}

impl ActivationState {
    /// The state's identity.
    #[must_use]
    pub fn instance_key(&self) -> InstanceKey {
        InstanceKey {
            subscriber: self.subscriber.clone(),
            instance_id: self.instance_id,
            key: self.key.clone(),
            tenant: self.tenant.clone(),
        }
    }

    /// The identity of the subscription the state belongs to.
    #[must_use]
    pub fn subscription_key(&self) -> InstanceKey {
        InstanceKey {
            subscriber: self.subscriber.clone(),
            instance_id: self.instance_id,
            key: self.key.clone(),
            tenant: self.subscription_tenant.clone(),
        }
    }
}

/// A `(subscriber, tenant)` pair a request wrote states for: the unit one
/// notification is published per. The tenant is the subscription's, which the
/// subscriber holds its broker interest at — not the tenant a subtree
/// subscription's state is answered for.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubscriberTenant {
    /// The consumer identity.
    pub subscriber: String,
    /// The subscription's tenant, a bare lowercase UUID string.
    pub tenant: String,
}

/// The request-scoped accumulator of the pairs a request's changes wrote
/// activation states for, each once, in the order the request first touched
/// it. It travels beside the touched tenants of the cache broadcast and feeds
/// the end-of-request notification publish.
#[domain_model]
#[derive(Debug, Default, Clone)]
pub struct ActivationPairs {
    pairs: Vec<SubscriberTenant>,
}

impl ActivationPairs {
    /// An empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Remember the pairs a committed change wrote, keeping each once.
    pub fn remember(&mut self, written: impl IntoIterator<Item = SubscriberTenant>) {
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-22
        for pair in written {
            if !self.pairs.contains(&pair) {
                self.pairs.push(pair);
            }
        }
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-22
    }

    /// The pairs, in first-touch order.
    #[must_use]
    pub fn pairs(&self) -> &[SubscriberTenant] {
        &self.pairs
    }

    /// Whether the request wrote no state.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }
}

/// The subscriber of a call: the subject of the caller's security context,
/// never an argument the caller passes.
#[must_use]
pub fn subscriber_of(ctx: &SecurityContext) -> String {
    ctx.subject_id().to_string()
}

/// The subscriber of a consumer call — a registration, a report or an
/// unsubscribe — once the caller is known to be one: a subscriber is a gear's
/// service principal, not a person, so a subject of an interactive subject
/// type is refused before anything is read or written. A subject without a
/// type is accepted: a gear may build its context without one, and the
/// identity stays trusted, not verified.
///
/// # Errors
/// [`DomainError::Unauthorized`] when the subject is of an interactive subject
/// type — the same terminal refusal as a denied read decision.
pub fn calling_subscriber(ctx: &SecurityContext) -> Result<String, DomainError> {
    if crate::domain::stepup::is_interactive_subject(ctx) {
        return Err(DomainError::Unauthorized {
            resource: settings_service_sdk::gts::VALUE_SCHEMA,
        });
    }
    Ok(subscriber_of(ctx))
}

/// A tenant id as the tables hold it: a bare lowercase UUID string.
#[must_use]
pub fn tenant_text(tenant: Uuid) -> String {
    tenant.as_hyphenated().to_string()
}

/// Counters of the key's mutation lock: `settings_mutation_lock_total{result}`
/// and `settings_mutation_lock_wait_seconds`.
pub trait LockMetrics: Send + Sync {
    /// An acquisition that succeeded after `wait`.
    fn acquired(&self, wait: Duration);
    /// A wait that ran out its budget after `wait`.
    fn exhausted(&self, wait: Duration);
    /// An unlock that failed, a lock session that reconnected while the lock
    /// was held, or an acquisition the lock backend could not attempt.
    fn error(&self);
}

/// Counts nothing; the test binding.
#[domain_model]
pub struct NoLockMetrics;

impl LockMetrics for NoLockMetrics {
    fn acquired(&self, _wait: Duration) {}
    fn exhausted(&self, _wait: Duration) {}
    fn error(&self) {}
}

/// The activation instruments beyond the lock's: the delivery, the call of
/// silence, the forgetting, the reports and the four gauges the delivery loop
/// refreshes. No label carries a key, a tenant, a value or a hash.
pub trait NotifyMetrics: Send + Sync {
    /// `settings_notify_publish_to_deliver_seconds{event}`: from an event's
    /// `occurred_at` to its receipt, `event` being `cache_invalidate` or
    /// `change_notification`.
    fn publish_to_deliver(&self, event: SignalEvent, elapsed: Duration);
    /// `settings_notify_response_latency_seconds{late}`: from the state's
    /// `changed_at` to the report that settled it, `late` when the state it
    /// settled was `silent` — excluded from the 30 s p95 target.
    fn response_latency(&self, elapsed: Duration, late: bool);
    /// `settings_notify_redeliveries_total`: one per notification the delivery
    /// loop's scan published and the broker accepted.
    fn redelivery(&self);
    /// `settings_activation_awaiting`: the `awaiting` states.
    fn awaiting(&self, count: u64);
    /// `settings_notify_subscriptions`: the registered subscriptions, one per
    /// instance, key and tenant.
    fn subscriptions(&self, count: u64);
    /// `settings_activation_silent`: the `silent` states.
    fn silent(&self, count: u64);
    /// `settings_activation_silent_subscriptions`: the subscriptions with
    /// `silent_since` set.
    fn silent_subscriptions(&self, count: u64);
    /// `settings_activation_silenced_total`: one state the delivery loop called
    /// silent.
    fn silenced(&self);
    /// `settings_activation_incomplete_total`: one transition of an account
    /// into `incomplete` by a call of silence.
    fn incomplete(&self);
    /// `settings_activation_forgotten_total`: one subscription forgotten after
    /// `SILENT_FORGET_SECONDS`.
    fn forgotten(&self);
    /// `settings_notify_reactions_total{outcome}`: the status a report settled.
    fn reaction(&self, outcome: ActivationStatus);
    /// `settings_notify_reports_total{result}`: each answer of a report under
    /// exactly one of `applied`, `not_subscribed`, `ignored_no_row`,
    /// `ignored_stale` and `ignored_repeat`; an error is counted on none.
    fn report(&self, result: ReportOutcome);
    /// `settings_activation_evictions_total{result}`: one registration-cap
    /// decision, `evicted` or `refused`.
    fn eviction(&self, result: EvictionResult);
}

/// Counts nothing; the test binding.
#[domain_model]
pub struct NoNotifyMetrics;

impl NotifyMetrics for NoNotifyMetrics {
    fn publish_to_deliver(&self, _event: SignalEvent, _elapsed: Duration) {}
    fn response_latency(&self, _elapsed: Duration, _late: bool) {}
    fn redelivery(&self) {}
    fn awaiting(&self, _count: u64) {}
    fn subscriptions(&self, _count: u64) {}
    fn silent(&self, _count: u64) {}
    fn silent_subscriptions(&self, _count: u64) {}
    fn silenced(&self) {}
    fn incomplete(&self) {}
    fn forgotten(&self) {}
    fn reaction(&self, _outcome: ActivationStatus) {}
    fn report(&self, _result: ReportOutcome) {}
    fn eviction(&self, _result: EvictionResult) {}
}

/// A lock held on one key.
#[async_trait]
pub trait HeldKey: Send {
    /// Release the lock and await the release. A failed release is logged and
    /// counted by the holder, never raised: the mutation it surrounded already
    /// has its outcome.
    async fn release(self: Box<Self>);
}

/// The named advisory lock of a setting key.
///
/// One key has one lock across every replica and two keys never share one; the
/// waiter polls on its own schedule, within a budget, and a wait that runs out
/// fails the mutation as `Unavailable` with nothing done.
#[async_trait]
pub trait KeyLocks: Send + Sync {
    /// Take the lock of `key`, waiting at most the lock's budget, further
    /// capped by `cap` (a batch's remaining request deadline).
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the budget is exhausted, or the lock
    /// backend cannot be reached.
    async fn acquire(
        &self,
        key: &str,
        cap: Option<Duration>,
    ) -> Result<Box<dyn HeldKey>, DomainError>;
}

/// What a plaintext fetch for an activation state is asked for.
#[domain_model]
#[derive(Debug, Clone, Copy)]
pub struct PlaintextRequest<'a> {
    /// The declaration whose per-setting decision gates the fetch.
    pub declaration_id: Uuid,
    /// The setting key.
    pub key: &'a str,
    /// The tenant of the change, which the `secret_use` record is about.
    pub audit_tenant: Uuid,
    /// The tenant whose Credential Store entry holds the plaintext: the
    /// change's own for a staged secret, an ancestor's for an inherited one.
    pub source_tenant: Uuid,
    /// The store reference to read.
    pub secret_ref: &'a str,
}

/// The in-process use of the Secret Manager's `resolve_plaintext` an
/// activation state needs: an inherited fallback's plaintext after a `revert`
/// or `remove_value`, a staged secret's after a batch `set` adopts it.
///
/// Under the service's own identity: the per-setting authorization decision for
/// that identity first, then the store read, then one `secret_use` record
/// attributed to it, written on its own so that it stays when the change later
/// rolls back. The plaintext comes back in the redacting, zeroizing wrapper
/// and never leaves the process.
#[async_trait]
pub trait PlaintextFetcher: Send + Sync {
    /// Fetch the plaintext once.
    ///
    /// # Errors
    /// [`DomainError`] when the decision is a denial or cannot be obtained, the
    /// store read fails, or the `secret_use` record cannot be written; the
    /// change is refused with nothing of it stored.
    async fn fetch(&self, request: PlaintextRequest<'_>) -> Result<SecretString, DomainError>;
}

#[cfg(test)]
pub mod testing;

#[cfg(test)]
#[path = "mod_tests.rs"]
mod mod_tests;

#[cfg(test)]
#[path = "subtree_tests.rs"]
mod subtree_tests;

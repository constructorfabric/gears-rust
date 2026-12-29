//! Ports the write path depends on whose bindings arrive later or live in
//! infrastructure: the Secret Manager, the Change Publisher and the counters.

use async_trait::async_trait;
use secrecy::SecretString;
use serde_json::Value;
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::declaration::DeclarationStatus;
use crate::domain::error::DomainError;
use crate::domain::metric_labels::{
    AuditKind, AuthzReason, ChangeType, DeclarationSource, LookupResult, Operation, Outcome,
    ReadSource, ResolveFailure, RetentionResult, ScopeClass, ScopeKind, SecretUseResult,
    StepUpResult,
};

/// Holds `secret`-trait plaintext outside this service and hands back a
/// reference. The real binding is the Credential Store; with nothing bound a
/// write to a secret setting is refused as unavailable rather than stored in
/// plaintext, and no handle resolves.
#[async_trait]
pub trait SecretManager: Send + Sync {
    /// Mint the reference a store for the setting at `tenant` will use, unique
    /// to that write. Minted apart from the store so the caller can record it
    /// before the entry exists.
    fn mint_reference(&self, key: &str, tenant: Uuid) -> String;

    /// Store `plaintext` for the setting at `tenant` under `secret_ref`, a
    /// reference from [`Self::mint_reference`].
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when no store is bound or it cannot answer
    /// — which does not say whether the entry exists: the caller's record of
    /// the reference is what reclaims it either way.
    async fn store_secret(
        &self,
        key: &str,
        tenant: Uuid,
        secret_ref: &str,
        plaintext: &Value,
    ) -> Result<(), DomainError>;

    /// The plaintext behind `secret_ref`, stored for the setting at `tenant`,
    /// wrapped as the store hands it over: redacted in `Debug`, zeroed on drop,
    /// read only through `expose_secret()`.
    ///
    /// # Errors
    /// [`DomainError::NotFound`] on the value when the store holds no entry,
    /// [`DomainError::Unavailable`] when it cannot answer.
    async fn resolve_plaintext(
        &self,
        key: &str,
        tenant: Uuid,
        secret_ref: &str,
    ) -> Result<SecretString, DomainError>;

    /// Release the entry behind `secret_ref`; an absent entry is already done.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the store cannot answer.
    async fn delete_secret(
        &self,
        key: &str,
        tenant: Uuid,
        secret_ref: &str,
    ) -> Result<(), DomainError>;
}

/// The binding while no Credential Store is available.
#[domain_model]
pub struct NoSecretManager;

const NO_STORE: &str = "secret values are not supported: no Secret Manager is bound";

#[async_trait]
impl SecretManager for NoSecretManager {
    fn mint_reference(&self, _key: &str, tenant: Uuid) -> String {
        format!("unbound-{tenant}")
    }

    async fn store_secret(
        &self,
        _key: &str,
        _tenant: Uuid,
        _secret_ref: &str,
        _plaintext: &Value,
    ) -> Result<(), DomainError> {
        Err(DomainError::Unavailable {
            detail: NO_STORE.to_owned(),
        })
    }

    async fn resolve_plaintext(
        &self,
        _key: &str,
        _tenant: Uuid,
        _secret_ref: &str,
    ) -> Result<SecretString, DomainError> {
        Err(DomainError::Unavailable {
            detail: NO_STORE.to_owned(),
        })
    }

    async fn delete_secret(
        &self,
        _key: &str,
        _tenant: Uuid,
        _secret_ref: &str,
    ) -> Result<(), DomainError> {
        Err(DomainError::Unavailable {
            detail: NO_STORE.to_owned(),
        })
    }
}

/// Decides whether a machine caller may resolve one setting's plaintext.
///
/// The decision is per setting: the resource is the value type and the
/// declaration is its id, so a service is granted the secrets it needs one at
/// a time or by a wider grant, never by holding the reader.
#[async_trait]
pub trait SecretResolveGate: Send + Sync {
    /// Refuse or permit `ctx` to resolve the declaration's plaintext.
    ///
    /// # Errors
    /// [`DomainError::Unauthorized`] on the value when the decision is deny or
    /// cannot be obtained.
    async fn may_resolve(
        &self,
        ctx: &toolkit_security::SecurityContext,
        declaration_id: Uuid,
    ) -> Result<(), DomainError>;
}

/// What the write path publishes after a change is durably committed, or
/// after it was rejected.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueEvent {
    /// `value_changed`: a value was stored.
    Changed {
        /// The setting key.
        key: String,
        /// The scope, as a tenant id.
        tenant_id: Uuid,
        /// Who set it.
        actor: String,
        /// The tenant the actor acted from. The broker event names the actor
        /// only when this is `tenant_id` (the upward disclosure boundary).
        actor_tenant: Uuid,
        /// The change set the write belonged to.
        change_set_id: Uuid,
    },
    /// `declaration_registered`: a gear's declaration was stored.
    DeclarationRegistered {
        /// The setting key.
        key: String,
        /// The module that contributed it.
        actor: String,
    },
    /// `declaration_retired`: a declaration left resolution.
    DeclarationRetired {
        /// The setting key.
        key: String,
        /// Who retired it.
        actor: String,
    },
    /// `declaration_updated`: a contributed declaration's descriptive
    /// metadata changed in place on its owner's reconcile.
    ///
    /// The reconcile is the **only** path that can change these fields on a
    /// contributed declaration — the administrative edit refuses one outright
    /// (`409 ContributedDeclarationImmutable`) — and it runs unattended on
    /// every boot of the owning gear. The reconcile writes a tenantless audit
    /// record of the change in its own transaction (§4.2 *Module Contribution
    /// Reconciler*); this event is what a consumer learns the change from.
    DeclarationUpdated {
        /// The setting key.
        key: String,
        /// The module whose reconcile changed it.
        actor: String,
    },
    /// `declaration_reactivated`: a retired declaration is live again.
    DeclarationReactivated {
        /// The setting key.
        key: String,
        /// Who revived it.
        actor: String,
    },
    /// `value_change_failed`: a change was rejected, as a best-effort
    /// notification beside the response.
    ChangeFailed {
        /// The setting key.
        key: String,
        /// The scope, as a tenant id: the tenant written at. For a refusal
        /// before the target was gated, the tenant asked for only when the
        /// caller has authority over it, the caller's own otherwise.
        tenant_id: Uuid,
        /// Who tried.
        actor: String,
        /// The tenant the actor acted from. The broker event names the actor
        /// only when this is `tenant_id` (the upward disclosure boundary).
        actor_tenant: Uuid,
        /// Why: a stable code (`DomainError::event_reason`), never the
        /// error's text.
        reason: String,
        /// The change set the attempt belonged to: the batch's, or the single
        /// write's own — minted before the gate, so a refusal anywhere carries
        /// it and the events of one request can be grouped by it. Delivery is
        /// best-effort, so the events that arrive may not be its whole outcome.
        change_set_id: Uuid,
    },
    /// `secret_used`: a secret's plaintext was resolved through the
    /// machine-only reader path. The value stays masked: the event names the
    /// secret, never carries it.
    SecretUsed {
        /// The setting key.
        key: String,
        /// The tenant the plaintext was resolved for.
        tenant_id: Uuid,
        /// The subject id of the service that resolved it.
        resolving_service: String,
        /// The `request_id` of the `secret_use` audit record of the
        /// resolution, not the record's own id.
        request_id: String,
    },
}

/// The Change Publisher port: the domain events go to the Event Broker's
/// settings events topic, best-effort, after the change they describe.
#[async_trait]
pub trait ChangePublisher: Send + Sync {
    /// Publish one event; never fails the write it describes.
    async fn publish(&self, event: ValueEvent);
}

/// The step-up-gated operations `settings_step_up_total` counts under.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpOperation {
    /// A value set.
    Set,
    /// A value reverted to its fallback.
    Revert,
    /// A value removed.
    Remove,
    /// A batch of value changes.
    Batch,
    /// A secret staged.
    Stage,
    /// Values cloned from one tenant to another.
    Clone,
    /// A declaration retired.
    Retire,
    /// A retired declaration reactivated.
    Reactivate,
    /// A declaration evolved to a successor key.
    Evolve,
    /// A declaration's behavior-affecting metadata updated.
    Update,
    /// A retired declaration purged.
    Purge,
}

impl StepUpOperation {
    /// The `operation` label value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Revert => "revert",
            Self::Remove => "remove",
            Self::Batch => "batch",
            Self::Stage => "stage",
            Self::Clone => "clone",
            Self::Retire => "retire",
            Self::Reactivate => "reactivate",
            Self::Evolve => "evolve",
            Self::Update => "update",
            Self::Purge => "purge",
        }
    }
}

/// Counters the write path reports.
pub trait WriteMetrics: Send + Sync {
    /// `settings_value_writes_total` by result.
    fn value_write(&self, outcome: Outcome);
    /// `settings_step_up_total` by operation and result.
    fn step_up(&self, operation: StepUpOperation, result: StepUpResult);
    /// `settings_declaration_purge_secret_releases_total{result=ok}`: one
    /// Credential Store entry released after a declaration purge.
    fn purge_released(&self);
    /// `settings_declaration_purge_secret_releases_total{result=failed}`: one
    /// Credential Store entry a purge could not release.
    fn purge_release_failed(&self);
    /// `settings_changes_total` by change type and outcome: the
    /// per-type breakdown of [`Self::value_write`], one call per change whose
    /// kind is known.
    fn change(&self, change_type: ChangeType, outcome: Outcome);
}

/// What the managed lifecycle's passes report.
pub trait LifecycleMetrics: Send + Sync {
    /// `settings_needs_review` for one declaration source: the overrides
    /// flagged `needs_review` and awaiting an administrator's fix.
    fn needs_review(&self, source: DeclarationSource, count: u64);
    /// One audit retention pass: `settings_audit_retention_passes_total` by
    /// `result` (`ok` or `failed`) and `settings_audit_records_pruned_total` by
    /// `pruned`. A failed pass and one with nothing to prune both delete
    /// nothing; this is what tells them apart.
    fn retention_pass(&self, result: RetentionResult, pruned: u64);
    /// `settings_service_ready`: 1 while the lifecycle runs, 0 once it is told to
    /// stop.
    fn service_up(&self, up: bool);
    /// `settings_declarations` for one `source` and `status`.
    fn declarations(&self, source: DeclarationSource, status: DeclarationStatus, count: u64);
    /// `settings_values` for one `scope_class` and `scope_kind`.
    fn values(&self, scope_class: ScopeClass, scope_kind: ScopeKind, count: u64);
}

/// What the actor name lookup of a history page reports.
pub trait ActorNameMetrics: Send + Sync {
    /// One lookup pass: `settings_actor_name_lookups_total` and
    /// `settings_actor_name_lookup_duration_seconds` by `result` (`ok`,
    /// `degraded` or `skipped`). No actor identifier is ever a label.
    fn pass(&self, result: &'static str, duration: std::time::Duration);
}

/// Reports nothing; the test binding.
#[domain_model]
pub struct NoActorNameMetrics;

impl ActorNameMetrics for NoActorNameMetrics {
    fn pass(&self, _result: &'static str, _duration: std::time::Duration) {}
}

/// What the reader boundary reports about an effective-value read.
pub trait ReadMetrics: Send + Sync {
    /// `settings_cache_lookups_total` by `result` and `scope_class`, for a
    /// lookup that resolved to a value.
    fn lookup(&self, result: LookupResult, scope_class: ScopeClass);
    /// `settings_effective_read_duration_seconds` by `source` and
    /// `scope_class`.
    fn read(&self, source: ReadSource, scope_class: ScopeClass, seconds: f64);
    /// `settings_resolve_failures_total` by `reason`.
    fn resolve_failure(&self, reason: ResolveFailure);
}

/// What the enforcement points, the Secret Manager and the audit sink report.
pub trait SecurityMetrics: Send + Sync {
    /// `settings_authz_denial_total` by `operation` and `reason`.
    fn authz_denial(&self, operation: Operation, reason: AuthzReason);
    /// `settings_secret_use_total` by `result`.
    fn secret_use(&self, result: SecretUseResult);
    /// `settings_audit_events_total` by `kind`.
    fn audit_event(&self, kind: AuditKind);
}

/// Counts nothing; the test binding of every metrics port.
#[domain_model]
pub struct NoMetrics;

impl WriteMetrics for NoMetrics {
    fn value_write(&self, _outcome: Outcome) {}
    fn step_up(&self, _operation: StepUpOperation, _result: StepUpResult) {}
    fn purge_released(&self) {}
    fn purge_release_failed(&self) {}
    fn change(&self, _change_type: ChangeType, _outcome: Outcome) {}
}

impl LifecycleMetrics for NoMetrics {
    fn needs_review(&self, _source: DeclarationSource, _count: u64) {}
    fn retention_pass(&self, _result: RetentionResult, _pruned: u64) {}
    fn service_up(&self, _up: bool) {}
    fn declarations(&self, _source: DeclarationSource, _status: DeclarationStatus, _count: u64) {}
    fn values(&self, _scope_class: ScopeClass, _scope_kind: ScopeKind, _count: u64) {}
}

impl ReadMetrics for NoMetrics {
    fn lookup(&self, _result: LookupResult, _scope_class: ScopeClass) {}
    fn read(&self, _source: ReadSource, _scope_class: ScopeClass, _seconds: f64) {}
    fn resolve_failure(&self, _reason: ResolveFailure) {}
}

impl SecurityMetrics for NoMetrics {
    fn authz_denial(&self, _operation: Operation, _reason: AuthzReason) {}
    fn secret_use(&self, _result: SecretUseResult) {}
    fn audit_event(&self, _kind: AuditKind) {}
}

#[cfg(test)]
#[path = "ports_tests.rs"]
mod ports_tests;

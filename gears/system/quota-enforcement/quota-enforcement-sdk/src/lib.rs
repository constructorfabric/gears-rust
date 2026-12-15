//! Quota Enforcement SDK
//!
//! Public, transport-agnostic contract of the `quota-enforcement` gear. The
//! foundation ships the plugin side first, so plugin authors implement against
//! one dependency:
//!
//! - [`QuotaEnforcementStoragePluginV1`] with the closed [`StorageError`] and
//!   the I1 to I14 invariants (see the [`storage_plugin`] module docs).
//! - The domain types the contract references ([`models`]), including the
//!   wire attribution types of a subject-based evaluation request
//!   ([`EvaluationAttribution`]).
//! - GTS plugin specs and resource identifiers ([`gts`]). The quota subject
//!   and metric types belong to the quota resolver SDK.
//!
//! Singleton coordination for the sweepers is not a contract of this SDK: the
//! gear consumes the platform `cluster` gear's leader election (ADR-0006).
//!
//! Three client contracts serve callers, in process or over REST ([`rest`]):
//! [`QuotaManagerApi`] (Quota lifecycle and credit), [`QuotaEnforcementApi`]
//! (consumption, leases, snapshots) and [`QuotaOperatorApi`] (policies).
//!
//! Enable the `test-util` feature for a complete in-memory double of the
//! storage contract in `testing`.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

// The plugin specs are local declarations: quota-enforcement publishes them
// (`gts_publication(crates = [quota_enforcement_sdk])`), and a registry in
// another process gets them only that way.
toolkit_gts::declare_gts_inventory!();

pub mod bulk;
pub mod client;
pub mod engine;
pub mod gts;
pub mod models;
pub mod notifications;
pub mod odata;
pub mod period;
pub mod rest;
pub mod storage_plugin;
pub mod thresholds;

#[cfg(feature = "test-util")]
pub mod testing;

pub use bulk::{
    BulkCreateEntry, BulkCreateEnvelope, BulkCreateItem, BulkCreateQuotasRequest, BulkCreated,
    BulkCreatedItem, BulkDeactivateEntry, BulkDeactivateEnvelope, BulkDeactivateItem,
    BulkDeactivateQuotasRequest, BulkDeactivated, BulkDeactivatedItem, BulkRecord, BulkUpdateEntry,
    BulkUpdateEnvelope, BulkUpdateItem, BulkUpdateQuotasRequest, BulkUpdated, BulkUpdatedItem,
};
pub use client::{
    DeletePolicyRequest, ListPolicyVersionsRequest, QuotaEnforcementApi, QuotaEnforcementError,
    QuotaManagerApi, QuotaOperatorApi, ReadPolicyRequest, ReadQuotasRequest, RollbackPolicyRequest,
    UpdatePolicyRequest, UpdateQuotaRequest, quota_enforcement_api_ir, quota_manager_api_ir,
    quota_operator_api_ir,
};
pub use engine::{
    EngineConfigError, EngineError, EngineRegistration, EngineValidationInput, EnvironmentInputs,
    EvaluationBudget, EvaluationContext, EvaluationFailure, EvaluationMeter, EvaluationOutcome,
    EvaluationQuota, PolicySchemaSnapshot, QuotaResolutionEngineV1, QuotaScopeTier,
    ValidatedConfig, linked_engines,
};
pub use gts::{
    LEASE_RESOURCE, OPERATION_RESOURCE, POLICY_RESOURCE, QUOTA_RESOURCE,
    QuotaEnforcementStoragePluginSpecV1, QuotaNotificationSinkSpecV1,
};
pub use models::{
    AcquireLeaseOutcome, AcquireLeaseRequest, ActiveConditions, ActiveQuotaCounts, Actor,
    ApplicableQuotas, AppliedMutation, AttributionDigest, BackgroundTask, BatchDebitItem,
    BatchDebitRequest, BatchDecision, BatchItemOutcome, BatchItemRequest, BatchMode, BatchRecord,
    BatchResult, BootstrapBundle, CapPatch, ChargeReturn, CommitLeaseRequest, ConfigDefaults,
    CounterSnapshot, CreditRequest, DECISION_BLOB_VERSION, DeactivateOutcome, DebitChain,
    DebitPlan, DebitRequest, Decision, DecisionPreview, DecisionResult, EnforcementMode,
    EvaluatedDebit, EvaluatedLease, EvaluationAttribution, EventId, ExpiredLease,
    HeldAllocationCharges, HeldEntry, IdempotencyRecord, IdempotencyScope, IdempotencyWrite,
    LeaseHold, LeaseState, LeaseToken, MetricId, MetricKind, MetricRef, MutationResult,
    NO_APPLICABLE_QUOTA, NotificationEvent, NotificationEventKind, NotificationScope,
    OperationType, PageRequest, PageResult, PartialIdempotencyWrite, PayloadHash, PeriodId,
    PeriodType, PeriodWindow, PolicyDraft, PolicyId, PolicyPatch, PolicyScope, PolicySpec,
    PolicyUpdate, PolicyVersion, PolicyVersionMeta, PolicyVersionState, PreviewRequest, Quota,
    QuotaDebitPlan, QuotaDraft, QuotaFilter, QuotaId, QuotaMetadataViolation, QuotaPatch,
    QuotaSnapshot, QuotaSource, QuotaSpec, QuotaStatus, QuotaType, QuotaUpdate, QuotaView,
    ReleaseLeaseRequest, Retention, RollbackRequest, RollbackTarget, RollbackableOperation,
    SnapshotRequest, SnapshotSubject, SubjectClaim, SubjectRef, TenantId, ThresholdCrossing,
    TransitionOutcome, UnknownValue, UnwindError, ValidityWindow, ValidityWindowPatch,
    conditions_hold, plan_entries, plan_of, positive_amount, unwind,
};
pub use notifications::{
    DeliveryOutcome, DispatchError, NotificationDeliveryHandle, NotificationDeliveryV1, QuotaEvent,
    QuotaNotificationSinkV1,
};
pub use odata::QuotaFilterField;
pub use rest::{
    QuotaEnforcementApiRest, QuotaManagerApiRest, QuotaOperatorApiRest,
    quota_enforcement_api_rest_http_binding, quota_manager_api_rest_http_binding,
    quota_operator_api_rest_http_binding,
};
#[cfg(feature = "rest-client")]
pub use rest::{
    QuotaEnforcementApiRestClient, QuotaEnforcementApiRestResolvingClient,
    QuotaManagerApiRestClient, QuotaManagerApiRestResolvingClient, QuotaOperatorApiRestClient,
    QuotaOperatorApiRestResolvingClient,
};
pub use storage_plugin::{
    BatchEntry, BatchTimer, CONTRACT_MAJOR, EvaluatedBatch, EvaluatedMutation,
    QuotaEnforcementStoragePluginV1, StorageError,
};
pub use thresholds::threshold_crossings;

// The engine registration macro reaches `inventory` through the SDK.
#[doc(hidden)]
pub use inventory as __inventory;

//! Domain models for the `AuthZ` resolver gear.
//!
//! Based on `AuthZEN` 1.0 evaluation model with constraint extensions.

use std::collections::HashMap;

use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::constraints::Constraint;

/// Tenant hierarchy mode.
#[derive(
    Debug,
    Clone,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    schemars::JsonSchema,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TenantMode {
    /// Only the specified root tenant (no subtree expansion).
    RootOnly,
    /// The root tenant and all descendants (default).
    #[default]
    Subtree,
}

/// Controls how barriers (self-managed tenants) are handled during `AuthZ` evaluation.
///
/// Consistent with `tenant_resolver_sdk::BarrierMode`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    schemars::JsonSchema,
    utoipa::ToSchema,
)]
#[schema(as = AuthzBarrierMode)]
#[serde(rename_all = "snake_case")]
pub enum BarrierMode {
    /// Respect all barriers - stop at barrier boundaries (default).
    #[default]
    Respect,
    /// Ignore barriers - traverse through self-managed tenants.
    Ignore,
}

/// PEP-level capability declarations.
///
/// The PEP advertises which predicates it can enforce. The PDP uses these
/// capabilities to choose a supported constraint representation.
///
/// Advertise `GroupMembership` when the PEP can join `resource_group_membership`
/// with `gts_type`. For subtree queries, also advertise `GroupHierarchy`
/// when the PEP can join `resource_group_closure`.
///
/// The enforcer sends group capabilities only for resources that opt in to
/// native group predicates, have a canonical GTS type path, and support `id`.
/// `SecureORM` uses that type path to qualify membership rows in the query.
/// Without the required capabilities, a PDP enforcing a group restriction
/// must expand it to explicit resource IDs or deny access.
#[derive(
    Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// PEP understands tenant hierarchy constraints.
    TenantHierarchy,
    /// PEP can join against `resource_group_membership` to resolve group membership.
    /// Required by both `InGroup` and `InGroupSubtree`.
    GroupMembership,
    /// PEP can join against `resource_group_closure` to resolve group hierarchy.
    /// `InGroupSubtree` additionally requires [`Self::GroupMembership`] because
    /// closure traversal supplies groups while membership supplies resources.
    GroupHierarchy,
}

/// Reason for an explicit deny from the PDP.
#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema,
)]
pub struct DenyReason {
    /// Machine-readable error code.
    pub error_code: String,
    /// Human-readable details (optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

impl DenyReason {
    /// The subject lacks permission for the action on the resource.
    pub const INSUFFICIENT_PERMISSIONS: &'static str =
        toolkit_gts::gts_id!("cf.core.errors.err.v1~x.authz.errors.insufficient_permissions.v1");
    /// The request lacks, or carries malformed, input the policy needs.
    pub const INVALID_REQUEST: &'static str =
        toolkit_gts::gts_id!("cf.core.errors.err.v1~x.authz.errors.invalid_request.v1");

    /// A denial reason with `error_code` and no details.
    ///
    /// A batch denial must carry an error code (see
    /// [`check_batch_results`](crate::batch::check_batch_results)); plugins use
    /// the well-known codes above unless they define vendor-specific ones.
    #[must_use]
    pub fn new(error_code: impl Into<String>) -> Self {
        Self {
            error_code: error_code.into(),
            details: None,
        }
    }

    /// Adds human-readable details.
    #[must_use]
    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }
}

/// Authorization evaluation request.
///
/// Follows the `AuthZEN` 1.0 model: Subject + Action + Resource + Context.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
pub struct EvaluationRequest {
    /// The subject (who is making the request).
    pub subject: Subject,
    /// The action being performed.
    pub action: Action,
    /// The resource being accessed.
    pub resource: Resource,
    /// Additional context for the evaluation.
    pub context: EvaluationRequestContext,
}

/// The authenticated subject making the request.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
#[allow(clippy::struct_field_names)] // field names follow AuthZEN spec
pub struct Subject {
    /// Subject identifier (user ID, service ID).
    pub id: Uuid,
    /// Subject type (e.g., "user", "service").
    /// Serialized as `"type"` to match the `AuthZEN` spec.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub subject_type: Option<String>,
    /// Additional subject properties for policy evaluation.
    /// The subject's home tenant ID goes here as `"tenant_id"`.
    #[serde(default)]
    pub properties: HashMap<String, serde_json::Value>,
}

/// The action being performed.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
pub struct Action {
    /// Action name (e.g., "list", "get", "create", "update", "delete").
    pub name: String,
}

/// The resource being accessed.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
#[allow(clippy::struct_field_names)] // field names follow AuthZEN spec
pub struct Resource {
    /// Resource type identifier (e.g., "`gts.cf.core.users.user.v1~`").
    #[serde(rename = "type")]
    pub resource_type: String,
    /// Specific resource ID (for GET/UPDATE/DELETE on a single resource).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    /// Under the resource-condition contract, each entry requests equality on a target property.
    /// The SDK forwards this map to the configured PDP. The PEP must enforce the
    /// requested equalities together with policy restrictions.
    #[serde(default)]
    pub properties: HashMap<String, serde_json::Value>,
}

/// Tenant context for the evaluation.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
pub struct TenantContext {
    /// Tenant hierarchy mode (default: `Subtree`).
    #[serde(default)]
    pub mode: TenantMode,
    /// The context tenant ID (tenant being operated on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<Uuid>,
    /// Barrier enforcement mode (default: `Respect`).
    #[serde(default)]
    pub barrier_mode: BarrierMode,
    /// Required tenant status filter (e.g., `["active"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_status: Option<Vec<String>>,
}

/// Additional evaluation request context.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
#[allow(clippy::struct_field_names)] // field names follow design doc
pub struct EvaluationRequestContext {
    /// Tenant context for multi-tenant scoping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_context: Option<TenantContext>,
    /// Token scopes from the `AuthN` result.
    #[serde(default)]
    pub token_scopes: Vec<String>,
    /// Whether the PDP should return row-level constraints.
    /// Set to `true` for resource reads and writes, including CREATE. A
    /// standalone decision-only gate may accept absent constraints.
    /// An omitted wire field defaults to `false`. `PolicyEnforcer` sends
    /// `true` by default.
    #[serde(default)]
    pub require_constraints: bool,
    /// PEP capabilities (tells PDP what the PEP can handle).
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    /// Supported constraint properties (tells PDP which properties the PEP understands).
    #[serde(default)]
    pub supported_properties: Vec<String>,
    /// Original bearer token for PDP forwarding. Wrapped in `SecretString` to prevent
    /// accidental logging. Skipped during serialization, so it never crosses REST:
    /// the `PolicyEnforcer` fills it, and only an in-process PDP or plugin sees it.
    #[serde(skip)]
    pub bearer_token: Option<SecretString>,
}

/// Authorization evaluation response context.
///
/// Contains constraints (when `decision` is `true`) or deny reason
/// (when `decision` is `false`).
#[derive(
    Debug,
    PartialEq,
    Eq,
    Clone,
    Default,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    utoipa::ToSchema,
)]
pub struct EvaluationResponseContext {
    /// Row-level constraints to apply when `decision` is `true`.
    /// On an allow decision, an empty outer list is accepted only when the
    /// request allowed a decision without constraints.
    /// Multiple constraints are `ORed` (any one matching is sufficient).
    #[serde(default)]
    pub constraints: Vec<Constraint>,
    /// Reason for denial (present when `decision` is `false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_reason: Option<DenyReason>,
}

/// Authorization evaluation response.
///
/// The PDP returns a decision (allow/deny) and optionally a context
/// containing constraints or deny reason.
#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema,
)]
pub struct EvaluationResponse {
    /// Whether access is granted.
    pub decision: bool,
    /// Response context with constraints or deny reason.
    #[serde(default)]
    pub context: EvaluationResponseContext,
}

impl EvaluationResponse {
    /// A denial carrying `reason`. Every denial in a batch must carry an
    /// error code, so plugins build denials through this.
    #[must_use]
    pub fn deny(reason: DenyReason) -> Self {
        Self {
            decision: false,
            context: EvaluationResponseContext {
                constraints: Vec::new(),
                deny_reason: Some(reason),
            },
        }
    }
}

// Marker impls so these DTOs are accepted by `toolkit::OperationBuilder` /
// `#[toolkit::rest_contract]`. `RequestApiDto` / `ResponseApiDto` are tag
// traits with no required methods; the `Serialize` / `Deserialize` /
// `JsonSchema` / `ToSchema` derives above carry the real behavior.
mod _api_dto_markers {
    use super::{EvaluationRequest, EvaluationResponse};
    use toolkit::api::api_dto::{RequestApiDto, ResponseApiDto};

    impl RequestApiDto for EvaluationRequest {}
    impl ResponseApiDto for EvaluationResponse {}
}

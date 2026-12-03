// Derived from PR #6172 (eb-oop-showcase); keep on merge: the trimmed perf-pdp is the deliverable.
//! THE POLICY. Who may publish which event, and who reads which events.
//!
//! The broker asks a PDP before every publish and every read
//! (`event-broker/src/domain`: `authz.rs`, `ingest.rs`, `delivery.rs`,
//! `join_scope.rs`). This policy answers those questions for the performance
//! suite's two roles:
//!
//! - a user publishes only the events it owns and reads only its own events;
//! - a worker publishes for any owner in its tenant and reads its whole tenant.
//!
//! Every answer stays in the caller's own tenant. Anything the rules below do
//! not name is denied.

use async_trait::async_trait;
use authz_resolver_sdk::plugin_api::{BatchConcurrency, evaluate_batch_concurrently};
use authz_resolver_sdk::{
    AuthZResolverError, AuthZResolverPluginClient, BarrierMode, Constraint, EqPredicate,
    EvaluationBatchRequest, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
    Predicate, TenantMode,
};
use event_broker_sdk::gts_id;
use event_broker_sdk::{CONSUMER_GROUP_RESOURCE_TYPE, REQUEST_RESOURCE_TYPE};
use serde_json::Value;
use std::num::NonZeroUsize;
use toolkit_security::pep_properties::{OWNER_ID, OWNER_TENANT_ID};
use uuid::Uuid;

/// The role (`subject_type`) of a user that publishes and reads its own events.
pub const USER_ROLE: &str = gts_id!("cf.perf.identity.user.v1~");

/// The role (`subject_type`) of a worker that acts across its whole tenant.
pub const WORKER_ROLE: &str = gts_id!("cf.perf.identity.worker.v1~");

/// The resource property a publish names the event's subject type in
/// (`event-broker/src/domain/streaming/scope.rs`, `EVENT_SUBJECT_TYPE`).
const EVENT_SUBJECT_TYPE: &str = "event_subject_type";

/// The performance policy, an authz-resolver plugin. It holds no state: every
/// answer is read from the request alone.
#[derive(Debug, Clone, Copy, Default)]
pub struct PerfPolicy;

/// The two roles the policy knows.
#[derive(Debug, Clone, Copy)]
enum Role {
    User,
    Worker,
}

/// The caller of an admitted request: its role, its tenant and its id.
#[derive(Debug, Clone, Copy)]
struct Caller {
    role: Role,
    tenant: Uuid,
    id: Uuid,
}

impl Caller {
    /// The caller, when the request passes the rule every answer shares: a
    /// known role, a non-nil subject id, a non-nil tenant, and a tenant context
    /// of exactly that tenant, `root_only`, barriers respected. None means
    /// deny.
    fn admitted(request: &EvaluationRequest) -> Option<Self> {
        let role = match request.subject.subject_type.as_deref() {
            Some(role) if role == USER_ROLE => Role::User,
            Some(role) if role == WORKER_ROLE => Role::Worker,
            _ => return None,
        };
        let tenant = request
            .subject
            .properties
            .get("tenant_id")?
            .as_str()?
            .parse::<Uuid>()
            .ok()?;
        // A nil id names no caller, and some broker paths leave refusing one
        // to the PDP.
        if tenant.is_nil() || request.subject.id.is_nil() {
            return None;
        }
        let context = request.context.tenant_context.as_ref()?;
        let in_own_tenant = context.mode == TenantMode::RootOnly
            && context.root_id == Some(tenant)
            && context.barrier_mode == BarrierMode::Respect;
        in_own_tenant.then_some(Self {
            role,
            tenant,
            id: request.subject.id,
        })
    }
}

impl PerfPolicy {
    /// The answer to one request. Each resource and action the broker asks
    /// about goes to its rule; anything else is denied.
    fn decide(request: &EvaluationRequest) -> EvaluationResponse {
        let Some(caller) = Caller::admitted(request) else {
            return Self::deny();
        };
        let resource = request.resource.resource_type.as_str();
        let action = request.action.name.as_str();
        // Every action outside this allow-list is denied, including the
        // barrier overrides (`produce_ignore_barrier`,
        // `consume_ignore_barrier`): the suite's tenants do not cross barriers.
        let permitted = matches!(action, "produce" | "consume" | "manage" | "define");
        if !permitted {
            return Self::deny();
        }
        // A consumer group is defined on the group family only.
        if action == "define" {
            return if resource == CONSUMER_GROUP_RESOURCE_TYPE {
                Self::allow(&caller, request)
            } else {
                Self::deny()
            };
        }
        // Every other answer stays in the caller's own tenant.
        if !Self::names(request, OWNER_TENANT_ID, caller.tenant) {
            return Self::deny();
        }
        // Publish's type check names the event's subject type; the event-type
        // metadata probe does not. A user publishes only what it owns; a
        // worker publishes for any owner or none.
        if action == "produce" && resource != REQUEST_RESOURCE_TYPE {
            if request.resource.properties.contains_key(EVENT_SUBJECT_TYPE) {
                let owned = match caller.role {
                    Role::User => Self::names(request, OWNER_ID, caller.id),
                    Role::Worker => true,
                };
                if !owned {
                    return Self::deny();
                }
            }
            return Self::allow(&caller, request);
        }
        // A consume scope asks for constraints; the metadata view of the topic
        // asks for a decision only.
        if action == "consume" && request.context.require_constraints {
            return Self::consume_scope(&caller);
        }
        Self::allow(&caller, request)
    }

    /// The consume scope on the topic (`event-broker/src/domain/join_scope.rs`,
    /// `ConsumeGroup::e_call` and `ConsumeCall::single_type`): the constraint
    /// the broker checks on every event. A worker reads its whole tenant; a
    /// user reads only its own events. The tenant sits in every constraint.
    fn consume_scope(caller: &Caller) -> EvaluationResponse {
        let in_tenant = || Self::eq(OWNER_TENANT_ID, caller.tenant.to_string());
        let constraints = match caller.role {
            Role::User => vec![Constraint {
                predicates: vec![in_tenant(), Self::eq(OWNER_ID, caller.id.to_string())],
            }],
            Role::Worker => vec![Constraint {
                predicates: vec![in_tenant()],
            }],
        };
        Self::grant(constraints)
    }

    /// An allow in the caller's tenant: `eq(owner_tenant_id, <its tenant>)` when
    /// the request lists `owner_tenant_id` among the properties it can enforce,
    /// else no constraint (the PEP's compiler fails a constraint on a property
    /// it does not list, `authz-resolver-sdk/src/pep/compiler.rs`).
    fn allow(caller: &Caller, request: &EvaluationRequest) -> EvaluationResponse {
        let constraints = if Self::supports(request, OWNER_TENANT_ID) {
            vec![Constraint {
                predicates: vec![Self::eq(OWNER_TENANT_ID, caller.tenant.to_string())],
            }]
        } else {
            Vec::new()
        };
        Self::grant(constraints)
    }

    fn grant(constraints: Vec<Constraint>) -> EvaluationResponse {
        EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints,
                deny_reason: None,
            },
        }
    }

    fn deny() -> EvaluationResponse {
        EvaluationResponse {
            decision: false,
            context: EvaluationResponseContext::default(),
        }
    }

    fn eq(property: &str, value: String) -> Predicate {
        Predicate::Eq(EqPredicate::new(property, value))
    }

    /// Whether the request lists `property` in `supported_properties`.
    fn supports(request: &EvaluationRequest, property: &str) -> bool {
        request
            .context
            .supported_properties
            .iter()
            .any(|supported| supported == property)
    }

    /// Whether the resource property `property` is the id `value`.
    fn names(request: &EvaluationRequest, property: &str, value: Uuid) -> bool {
        request.resource.properties.get(property) == Some(&Value::String(value.to_string()))
    }
}

#[async_trait]
impl AuthZResolverPluginClient for PerfPolicy {
    async fn evaluate(
        &self,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, AuthZResolverError> {
        Ok(Self::decide(&request))
    }

    async fn evaluate_batch(
        &self,
        batch: &EvaluationBatchRequest,
    ) -> Result<Vec<EvaluationResponse>, AuthZResolverError> {
        // The policy holds no state and does no I/O: evaluate one item at a
        // time, in request order, so each result equals the single evaluation.
        let limits = BatchConcurrency::new(NonZeroUsize::MIN, 1);
        evaluate_batch_concurrently(batch, &limits, |request| async move {
            Ok(Self::decide(&request))
        })
        .await
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod policy_tests;

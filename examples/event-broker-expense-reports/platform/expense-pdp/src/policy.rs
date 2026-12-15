//! THE POLICY. Who may publish which event, and who reads which events.
//!
//! The broker asks a PDP before every publish and every read
//! (`event-broker/src/domain`: `authz.rs`, `ingest.rs`, `delivery.rs`,
//! `join_scope.rs`). This policy answers those questions for the example's two
//! roles:
//!
//! - an employee requests reports for itself and reads its own ready reports
//!   and its tenant's completions;
//! - a worker reads every request of its tenant and publishes the ready and
//!   completed events.
//!
//! It also answers the reports service, which asks before it reads a stored
//! report, lists the caller's reports or counts her tenant's completed
//! reports: an employee reads and lists only her own, and counts every
//! user's of her own tenant.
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
use event_broker_sdk::{CONSUMER_GROUP_RESOURCE_TYPE, REQUEST_RESOURCE_TYPE};
use reports_sdk::{ReportCompleted, ReportReady, ReportRequested};
use serde_json::Value;
use toolkit_gts::gts_id;
use toolkit_security::pep_properties::{OWNER_ID, OWNER_TENANT_ID};
use uuid::Uuid;

/// The role (`subject_type`) of a user who submits expense reports.
pub const EMPLOYEE_ROLE: &str = gts_id!("fabrikam.finance.reports.employee.v1~");

/// The role (`subject_type`) of the report workers' service accounts.
pub const WORKER_ROLE: &str = gts_id!("fabrikam.finance.reports.worker.v1~");

/// The topic every expense-report event is published to.
pub const TOPIC: &str = gts_id!("cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");

/// The subject type of a user's report: requested and ready events.
pub const REPORT_SUBJECT_TYPE: &str = gts_id!("fabrikam.finance.reports.report.v1~");

/// The reports service's report resource: one stored report, read by the
/// reports service's api role. The same id as [`REPORT_SUBJECT_TYPE`].
pub const REPORT_RESOURCE_TYPE: &str = gts_id!("fabrikam.finance.reports.report.v1~");

/// The subject type of a tenant's activity: completed events.
pub const ACTIVITY_SUBJECT_TYPE: &str = gts_id!("fabrikam.finance.reports.activity.v1~");

/// The resource property a publish names the event's subject type in
/// (`event-broker/src/domain/streaming/scope.rs`, `EVENT_SUBJECT_TYPE`).
const EVENT_SUBJECT_TYPE: &str = "event_subject_type";

/// The scope property a consume answer names event types in
/// (`event-broker/src/domain/streaming/scope.rs`, `EVENT_TYPE`).
const EVENT_TYPE: &str = "event_type";

/// The example's authorization policy, an authz-resolver plugin. It holds no
/// state: every answer is read from the request alone.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExpensePolicy;

/// The two roles the policy knows.
#[derive(Debug, Clone, Copy)]
enum Role {
    Employee,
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
            Some(role) if role == EMPLOYEE_ROLE => Role::Employee,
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
        // A nil tenant or subject id names no caller; it is never admitted.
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

impl ExpensePolicy {
    /// The answer to one request. Each resource and action the broker asks
    /// about goes to its rule; anything else is denied.
    fn decide(request: &EvaluationRequest) -> EvaluationResponse {
        let Some(caller) = Caller::admitted(request) else {
            return Self::deny();
        };
        let resource = request.resource.resource_type.as_str();
        let action = request.action.name.as_str();
        if resource == REQUEST_RESOURCE_TYPE {
            Self::decide_tenant_gate(&caller, request)
        } else if resource == CONSUMER_GROUP_RESOURCE_TYPE {
            Self::decide_group(&caller, request)
        } else if resource == TOPIC && action == "consume" {
            // A consume scope asks for constraints; the metadata view of the
            // topic asks for a decision only.
            if request.context.require_constraints {
                Self::decide_consume_scope(&caller)
            } else {
                Self::decide_metadata(&caller, request)
            }
        } else if resource == REPORT_RESOURCE_TYPE && matches!(action, "get" | "list") {
            Self::decide_report_read(&caller)
        } else if resource == REPORT_RESOURCE_TYPE && action == "count" {
            Self::decide_report_count(&caller)
        } else if action == "produce"
            && [
                ReportRequested::EVENT_TYPE_ID,
                ReportReady::EVENT_TYPE_ID,
                ReportCompleted::EVENT_TYPE_ID,
            ]
            .contains(&resource)
        {
            // Publish's type check names the event's subject type; the
            // metadata probe of an event type does not.
            if request.resource.properties.contains_key(EVENT_SUBJECT_TYPE) {
                Self::decide_produce(&caller, request)
            } else {
                Self::decide_metadata(&caller, request)
            }
        } else {
            Self::deny()
        }
    }

    /// The tenant gate on the request resource: may the caller act in the
    /// tenant the request names (`event-broker/src/domain/authz.rs`,
    /// `tenant_authorized`; publish's tenant check; JOIN's tenant check after
    /// its scope is refused). Only in its own tenant.
    fn decide_tenant_gate(caller: &Caller, request: &EvaluationRequest) -> EvaluationResponse {
        let gated = matches!(
            request.action.name.as_str(),
            "produce" | "consume" | "manage"
        );
        if gated && Self::names(request, OWNER_TENANT_ID, caller.tenant) {
            Self::allow(caller, request)
        } else {
            Self::deny()
        }
    }

    /// Publish's type check (`event-broker/src/domain/ingest.rs`,
    /// `authorize_publish`): an employee requests a report it owns; a worker
    /// readies an owned report or completes in the tenant with no owner. All in
    /// the caller's own tenant.
    fn decide_produce(caller: &Caller, request: &EvaluationRequest) -> EvaluationResponse {
        let event_type = request.resource.resource_type.as_str();
        let properties = &request.resource.properties;
        let owner = properties.get(OWNER_ID);
        let admitted = Self::names(request, OWNER_TENANT_ID, caller.tenant)
            && match caller.role {
                Role::Employee => {
                    event_type == ReportRequested::EVENT_TYPE_ID
                        && owner == Some(&Value::String(caller.id.to_string()))
                        && Self::names_subject_type(request, REPORT_SUBJECT_TYPE)
                }
                Role::Worker => {
                    (event_type == ReportReady::EVENT_TYPE_ID
                        && owner.is_some()
                        && Self::names_subject_type(request, REPORT_SUBJECT_TYPE))
                        || (event_type == ReportCompleted::EVENT_TYPE_ID
                            && owner.is_none()
                            && Self::names_subject_type(request, ACTIVITY_SUBJECT_TYPE))
                }
            };
        if admitted {
            Self::allow(caller, request)
        } else {
            Self::deny()
        }
    }

    /// The metadata reads (`event-broker/src/domain/authz.rs`,
    /// `MetadataAccess`): anyone may view the topic; each role may probe the
    /// event types it publishes.
    fn decide_metadata(caller: &Caller, request: &EvaluationRequest) -> EvaluationResponse {
        let resource = request.resource.resource_type.as_str();
        let visible = resource == TOPIC
            || match caller.role {
                Role::Employee => resource == ReportRequested::EVENT_TYPE_ID,
                Role::Worker => {
                    resource == ReportReady::EVENT_TYPE_ID
                        || resource == ReportCompleted::EVENT_TYPE_ID
                }
            };
        if visible {
            Self::allow(caller, request)
        } else {
            Self::deny()
        }
    }

    /// The consumer-group family (`event-broker/src/domain/delivery.rs`,
    /// `create_consumer_group` and `GroupCheck`): any caller creates a group in
    /// its own tenant, and uses or manages a group of its own tenant.
    fn decide_group(caller: &Caller, request: &EvaluationRequest) -> EvaluationResponse {
        let admitted = match request.action.name.as_str() {
            "define" => true,
            "consume" | "manage" => Self::names(request, OWNER_TENANT_ID, caller.tenant),
            _ => false,
        };
        if admitted {
            Self::allow(caller, request)
        } else {
            Self::deny()
        }
    }

    /// The consume scope on the topic (`event-broker/src/domain/join_scope.rs`,
    /// `ConsumeGroup::e_call` and `ConsumeCall::single_type`): alternatives
    /// the broker checks on every event. An employee reads its own ready
    /// reports and its tenant's completions; a worker reads its tenant's
    /// requests. The tenant sits in every alternative, next to the owner.
    fn decide_consume_scope(caller: &Caller) -> EvaluationResponse {
        let in_tenant = || Self::eq(OWNER_TENANT_ID, caller.tenant.to_string());
        let constraints = match caller.role {
            Role::Employee => vec![
                Constraint {
                    predicates: vec![
                        in_tenant(),
                        Self::eq(EVENT_TYPE, ReportReady::EVENT_TYPE_ID.to_owned()),
                        Self::eq(OWNER_ID, caller.id.to_string()),
                    ],
                },
                Constraint {
                    predicates: vec![
                        in_tenant(),
                        Self::eq(EVENT_TYPE, ReportCompleted::EVENT_TYPE_ID.to_owned()),
                    ],
                },
            ],
            Role::Worker => vec![Constraint {
                predicates: vec![
                    in_tenant(),
                    Self::eq(EVENT_TYPE, ReportRequested::EVENT_TYPE_ID.to_owned()),
                ],
            }],
        };
        Self::grant(constraints)
    }

    /// The reports service's reads, `get` of one report and `list` of the
    /// caller's reports: an employee reads the reports of her own tenant that
    /// she owns; a worker reads none.
    fn decide_report_read(caller: &Caller) -> EvaluationResponse {
        match caller.role {
            Role::Employee => Self::grant(vec![Constraint {
                predicates: vec![
                    Self::eq(OWNER_TENANT_ID, caller.tenant.to_string()),
                    Self::eq(OWNER_ID, caller.id.to_string()),
                ],
            }]),
            Role::Worker => Self::deny(),
        }
    }

    /// The reports service's count of the completed reports of the caller's
    /// tenant: an employee counts every user's reports of her own tenant; a
    /// worker counts none.
    fn decide_report_count(caller: &Caller) -> EvaluationResponse {
        match caller.role {
            Role::Employee => Self::grant(vec![Constraint {
                predicates: vec![Self::eq(OWNER_TENANT_ID, caller.tenant.to_string())],
            }]),
            Role::Worker => Self::deny(),
        }
    }

    /// An allow in the caller's tenant: `eq(owner_tenant_id, <its tenant>)` when the
    /// request lists `owner_tenant_id` among the properties it can enforce,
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

    /// Whether the publish names `subject_type` as the event's subject type.
    fn names_subject_type(request: &EvaluationRequest, subject_type: &str) -> bool {
        request
            .resource
            .properties
            .get(EVENT_SUBJECT_TYPE)
            .and_then(Value::as_str)
            == Some(subject_type)
    }
}

#[async_trait]
impl AuthZResolverPluginClient for ExpensePolicy {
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
        // The policy evaluates every item in memory, so the bound shapes the
        // fan-out (the helper builds each item's request only when it is
        // picked up) rather than limiting a backend; the helper's default
        // bound is used and the example adds no configuration of its own.
        evaluate_batch_concurrently(batch, &BatchConcurrency::default(), |request| async move {
            self.evaluate(request).await
        })
        .await
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod policy_tests;

//! The policy against the requests the broker sends, one test per rule group.
//!
//! Each request carries exactly the fields the broker's call sets: resource
//! type, action, resource properties, tenant context, `require_constraints` and
//! `supported_properties`, as `event-broker/src/domain` builds them
//! (`authz.rs`, `ingest.rs`, `delivery.rs`, `join_scope.rs`), and the subject
//! the PEP builds from the caller (`authz-resolver-sdk/src/pep/enforcer.rs`,
//! `build_request_with`).

use std::collections::HashMap;

use authz_resolver_sdk::{
    Action, AuthZResolverPluginClient, BarrierMode, EvaluationBatchRequest, EvaluationRequest,
    EvaluationRequestContext, EvaluationsSemantic, Resource, Subject, TenantContext, TenantMode,
};
use event_broker_sdk::{
    CONSUMER_GROUP_RESOURCE_TYPE, REQUEST_RESOURCE_TYPE, SUBSCRIPTION_RESOURCE_TYPE,
};
use reports_sdk::{ReportCompleted, ReportReady, ReportRequested};
use serde_json::{Value, json};
use toolkit_gts::gts_id;
use uuid::{Uuid, uuid};

use super::{
    ACTIVITY_SUBJECT_TYPE, EMPLOYEE_ROLE, ExpensePolicy, REPORT_SUBJECT_TYPE, TOPIC, WORKER_ROLE,
};

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");

const Q: &str = ReportRequested::EVENT_TYPE_ID;
const R: &str = ReportReady::EVENT_TYPE_ID;
const C: &str = ReportCompleted::EVENT_TYPE_ID;

/// Another topic of the same family, which the policy does not name.
const OTHER_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~fabrikam.finance.other.events.v1");

/// The `supported_properties` of every broker resource but the consume one.
const OWNER_TENANT_ONLY: &[&str] = &["owner_tenant_id"];
/// `CONSUME_PROPS` (`event-broker/src/domain/streaming/scope.rs`): the
/// `supported_properties` of a consume question on a topic.
const CONSUME_PROPS: &[&str] = &[
    "owner_tenant_id",
    "owner_id",
    "event_type",
    "event_subject_type",
];
/// The `supported_properties` of the reports service's report resource
/// (`owner_tenant_id`, `owner_id`, `id`).
const REPORT_PROPS: &[&str] = &["owner_tenant_id", "owner_id", "id"];

/// The report the reads below name.
const REPORT_ID: Uuid = uuid!("0193a1b2-0000-7000-8000-000000000001");

/// A caller as the PEP names it: `subject.id`, the `tenant_id` subject property
/// and `subject.subject_type`.
struct Persona {
    id: Uuid,
    tenant: Uuid,
    role: &'static str,
}

const ALICE: Persona = Persona {
    id: uuid!("11000000-0000-4000-8000-000000000001"),
    tenant: TENANT_A,
    role: EMPLOYEE_ROLE,
};
const BOB: Persona = Persona {
    id: uuid!("11000000-0000-4000-8000-000000000002"),
    tenant: TENANT_A,
    role: EMPLOYEE_ROLE,
};
const CARA: Persona = Persona {
    id: uuid!("11000000-0000-4000-8000-000000000003"),
    tenant: TENANT_B,
    role: EMPLOYEE_ROLE,
};
const WORKER_A: Persona = Persona {
    id: uuid!("22000000-0000-4000-8000-000000000001"),
    tenant: TENANT_A,
    role: WORKER_ROLE,
};

/// One PDP call as the broker sends it, before the PEP adds the caller.
struct Call {
    resource: &'static str,
    action: &'static str,
    /// `resource.id`: the one report a read names; none for every broker call.
    resource_id: Option<Uuid>,
    properties: Value,
    tenant_context: Option<TenantContext>,
    require_constraints: bool,
    supported_properties: &'static [&'static str],
}

impl Call {
    /// The request the PEP sends for `caller`.
    fn sent_by(self, caller: &Persona) -> EvaluationRequest {
        EvaluationRequest {
            subject: Subject {
                id: caller.id,
                subject_type: Some(caller.role.to_owned()),
                properties: HashMap::from([(
                    "tenant_id".to_owned(),
                    Value::String(caller.tenant.to_string()),
                )]),
            },
            action: Action {
                name: self.action.to_owned(),
            },
            resource: Resource {
                resource_type: self.resource.to_owned(),
                id: self.resource_id,
                properties: serde_json::from_value(self.properties).unwrap(),
            },
            context: EvaluationRequestContext {
                tenant_context: self.tenant_context,
                token_scopes: Vec::new(),
                require_constraints: self.require_constraints,
                capabilities: Vec::new(),
                supported_properties: self
                    .supported_properties
                    .iter()
                    .map(|property| (*property).to_owned())
                    .collect(),
                bearer_token: None,
            },
        }
    }
}

/// `root_only` at `tenant`, barriers respected: the context of every call an
/// example flow makes.
fn rooted_at(tenant: Uuid) -> TenantContext {
    TenantContext {
        mode: TenantMode::RootOnly,
        root_id: Some(tenant),
        barrier_mode: BarrierMode::Respect,
        tenant_status: None,
    }
}

/// `tenant_authorized` (`authz.rs`), publish's tenant check
/// (`IngestServiceImpl::reach`, `ingest.rs`) and JOIN's refusal check
/// (`ConsumeGroup::r_call`, `join_scope.rs`): `action` on the request resource,
/// rooted at `tenant`, naming `owner`.
fn tenant_gate(action: &'static str, tenant: Uuid, owner: Uuid, required: bool) -> Call {
    Call {
        resource: REQUEST_RESOURCE_TYPE,
        action,
        resource_id: None,
        properties: json!({ "owner_tenant_id": owner }),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: required,
        supported_properties: OWNER_TENANT_ONLY,
    }
}

/// The reports service's read of one report (`ReportReads::get_report`):
/// `get` on the report resource with the report's id and no properties,
/// rooted at `tenant`, constraints required.
fn report_get(tenant: Uuid, report: Uuid) -> Call {
    Call {
        resource: "gts.fabrikam.finance.reports.report.v1~",
        action: "get",
        resource_id: Some(report),
        properties: json!({}),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: true,
        supported_properties: REPORT_PROPS,
    }
}

/// The reports service's list of the caller's reports
/// (`ReportReads::list_reports`): `list` on the report resource with no id
/// and no properties, rooted at `tenant`, constraints required.
fn report_list(tenant: Uuid) -> Call {
    Call {
        resource: "gts.fabrikam.finance.reports.report.v1~",
        action: "list",
        resource_id: None,
        properties: json!({}),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: true,
        supported_properties: REPORT_PROPS,
    }
}

/// The reports service's count of the completed reports of the caller's
/// tenant (`ReportReads::count_completed`): `count` on the report resource
/// with no id and no properties, rooted at `tenant`, constraints required.
fn report_count(tenant: Uuid) -> Call {
    Call {
        resource: "gts.fabrikam.finance.reports.report.v1~",
        action: "count",
        resource_id: None,
        properties: json!({}),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: true,
        supported_properties: REPORT_PROPS,
    }
}

/// A call no service makes, shaped as the report reads are: `action` on
/// `resource` with no id and no properties, rooted at `tenant`, constraints
/// required.
fn report_shaped(resource: &'static str, action: &'static str, tenant: Uuid) -> Call {
    Call {
        resource,
        action,
        resource_id: None,
        properties: json!({}),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: true,
        supported_properties: REPORT_PROPS,
    }
}

/// Publish's barrier override (`authorize_publish`, `ingest.rs`).
fn publish_barrier_override(event_type: &'static str, tenant: Uuid) -> Call {
    Call {
        resource: event_type,
        action: "produce_ignore_barrier",
        resource_id: None,
        properties: json!({ "owner_tenant_id": tenant, "event_type_id": event_type }),
        tenant_context: Some(TenantContext {
            mode: TenantMode::RootOnly,
            root_id: Some(tenant),
            barrier_mode: BarrierMode::Ignore,
            tenant_status: None,
        }),
        require_constraints: false,
        supported_properties: OWNER_TENANT_ONLY,
    }
}

/// `produce` on an event type, rooted at the caller's tenant: publish's type
/// check (`authorize_publish`, `ingest.rs`) when `properties` name the subject
/// type, the metadata produce probe (`MetadataAccess::produce_request`,
/// `authz.rs`) when they do not. Neither sets the barrier mode, so it is the
/// default, `respect`.
fn produce_on(event_type: &'static str, caller_tenant: Uuid, properties: Value) -> Call {
    Call {
        resource: event_type,
        action: "produce",
        resource_id: None,
        properties,
        tenant_context: Some(rooted_at(caller_tenant)),
        require_constraints: false,
        supported_properties: OWNER_TENANT_ONLY,
    }
}

/// The metadata consume view (`MetadataAccess::view_request`, `authz.rs`).
fn topic_view(topic: &'static str, caller_tenant: Uuid) -> Call {
    Call {
        resource: topic,
        action: "consume",
        resource_id: None,
        properties: json!({ "topic_id": topic, "owner_tenant_id": caller_tenant }),
        tenant_context: Some(rooted_at(caller_tenant)),
        require_constraints: false,
        supported_properties: CONSUME_PROPS,
    }
}

/// JOIN's barrier right (`ConsumeGroup::i_call`, `join_scope.rs`).
fn barrier_right(tenant: Uuid) -> Call {
    Call {
        resource: TOPIC,
        action: "consume_ignore_barrier",
        resource_id: None,
        properties: json!({ "owner_tenant_id": tenant, "topic_id": TOPIC }),
        tenant_context: Some(TenantContext {
            mode: TenantMode::RootOnly,
            root_id: Some(tenant),
            barrier_mode: BarrierMode::Ignore,
            tenant_status: None,
        }),
        require_constraints: false,
        supported_properties: OWNER_TENANT_ONLY,
    }
}

/// JOIN's consume question E (`ConsumeGroup::e_call`, `join_scope.rs`) for an
/// interest in every event type of the topic, rooted at `tenant`; also the
/// shape of a stream's scope refresh.
fn consume_scope(tenant: Uuid) -> Call {
    Call {
        resource: TOPIC,
        action: "consume",
        resource_id: None,
        properties: json!({
            "owner_tenant_id": tenant,
            "topic_id": TOPIC,
            "event_type_patterns": ["gts.cf.core.events.event.v1~fabrikam.finance.reports.*"],
            "event_types": [C, R, Q],
            "event_subject_type_patterns": [ACTIVITY_SUBJECT_TYPE, REPORT_SUBJECT_TYPE],
        }),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: true,
        supported_properties: CONSUME_PROPS,
    }
}

/// Delivery's single-type question (`ConsumeCall::single_type`,
/// `join_scope.rs`): E naming one event type.
fn single_type_scope(tenant: Uuid, event_type: &'static str) -> Call {
    Call {
        resource: TOPIC,
        action: "consume",
        resource_id: None,
        properties: json!({
            "owner_tenant_id": tenant,
            "topic_id": TOPIC,
            "event_type_patterns": ["gts.cf.core.events.event.v1~fabrikam.finance.reports.*"],
            "event_types": [event_type],
            "event_subject_type_patterns": [REPORT_SUBJECT_TYPE],
        }),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: true,
        supported_properties: CONSUME_PROPS,
    }
}

/// `action` on the consumer-group family, rooted at `tenant`: group create
/// (`create_consumer_group`, `delivery.rs`) with no properties, the group check
/// of an anonymous group (`GroupCheck::new`, `delivery.rs`) with the group's
/// tenant and id.
fn group_family(action: &'static str, tenant: Uuid, properties: Value) -> Call {
    Call {
        resource: CONSUMER_GROUP_RESOURCE_TYPE,
        action,
        resource_id: None,
        properties,
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: false,
        supported_properties: OWNER_TENANT_ONLY,
    }
}

/// The policy's answer, as the plugin API returns it, in JSON.
async fn answer(request: EvaluationRequest) -> Value {
    let response = ExpensePolicy.evaluate(request).await.unwrap();
    serde_json::to_value(&response).unwrap()
}

/// An anonymous consumer group's id.
const GROUP_ID: &str =
    gts_id!("gts.cf.core.events.consumer_group.v1~3f2b6c1e-8d4a-4f7b-9c2e-1a5d7e9b0c41");

#[tokio::test]
async fn the_tenant_gate_admits_only_the_callers_own_tenant() {
    let allowed_in_a = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" }
        ] }] }
    });
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    assert_eq!(answer(request).await, allowed_in_a, "Alice produces in A");

    let request = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&CARA);
    assert_eq!(answer(request).await, denied, "Cara produces in A");

    let request = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        allowed_in_a,
        "worker-a produces in A"
    );

    let request = tenant_gate("consume", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    assert_eq!(answer(request).await, allowed_in_a, "the stream gate");

    let request = tenant_gate("consume", TENANT_A, TENANT_A, true).sent_by(&ALICE);
    assert_eq!(answer(request).await, allowed_in_a, "JOIN's tenant check");

    let request = tenant_gate("manage", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed_in_a,
        "an anonymous group delete"
    );

    let request = tenant_gate("produce", TENANT_A, TENANT_B, false).sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "the owner tenant is B");

    let request = tenant_gate("define", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "an action outside the gate");

    let request = Call {
        supported_properties: &[],
        ..tenant_gate("produce", TENANT_A, TENANT_A, false)
    }
    .sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        json!({ "decision": true, "context": { "constraints": [] } }),
        "no owner_tenant_id in supported_properties"
    );
}

#[tokio::test]
async fn the_barrier_rights_are_never_granted() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = publish_barrier_override(Q, TENANT_A).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "Alice's publish barrier override"
    );

    let request = publish_barrier_override(R, TENANT_A).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        denied,
        "worker-a's publish barrier override"
    );

    let request = barrier_right(TENANT_A).sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "Alice's JOIN barrier right");

    let request = barrier_right(TENANT_A).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        denied,
        "worker-a's JOIN barrier right"
    );
}

#[tokio::test]
async fn a_publish_is_admitted_only_for_the_callers_own_role_and_owner() {
    let allowed_in_a = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" }
        ] }] }
    });
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    // (caller, event type, the publish's resource properties, answer, case)
    let cases = [
        (
            &ALICE,
            Q,
            json!({
                "event_type_id": Q,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": REPORT_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
            &allowed_in_a,
            "Alice requests her own report",
        ),
        (
            &ALICE,
            Q,
            json!({
                "event_type_id": Q,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": REPORT_SUBJECT_TYPE,
                "owner_id": BOB.id,
            }),
            &denied,
            "Alice requests a report for Bob",
        ),
        (
            &ALICE,
            R,
            json!({
                "event_type_id": R,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": REPORT_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
            &denied,
            "Alice publishes a ready report",
        ),
        (
            &ALICE,
            Q,
            json!({
                "event_type_id": Q,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": ACTIVITY_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
            &denied,
            "Alice requests an activity",
        ),
        (
            &ALICE,
            Q,
            json!({
                "event_type_id": Q,
                "owner_tenant_id": TENANT_B,
                "event_subject_type": REPORT_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
            &denied,
            "Alice requests a report in B",
        ),
        (
            &WORKER_A,
            R,
            json!({
                "event_type_id": R,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": REPORT_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
            &allowed_in_a,
            "worker-a readies Alice's report",
        ),
        (
            &WORKER_A,
            R,
            json!({
                "event_type_id": R,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": REPORT_SUBJECT_TYPE,
            }),
            &denied,
            "worker-a readies a report with no owner",
        ),
        (
            &WORKER_A,
            R,
            json!({
                "event_type_id": R,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": ACTIVITY_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
            &denied,
            "worker-a readies an activity",
        ),
        (
            &WORKER_A,
            C,
            json!({
                "event_type_id": C,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": ACTIVITY_SUBJECT_TYPE,
            }),
            &allowed_in_a,
            "worker-a completes in A",
        ),
        (
            &WORKER_A,
            C,
            json!({
                "event_type_id": C,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": ACTIVITY_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
            &denied,
            "worker-a completes with an owner",
        ),
        (
            &WORKER_A,
            C,
            json!({
                "event_type_id": C,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": REPORT_SUBJECT_TYPE,
            }),
            &denied,
            "worker-a completes a report subject",
        ),
        (
            &WORKER_A,
            Q,
            json!({
                "event_type_id": Q,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": REPORT_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
            &denied,
            "worker-a requests Alice's report",
        ),
        (
            &WORKER_A,
            Q,
            json!({
                "event_type_id": Q,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": ACTIVITY_SUBJECT_TYPE,
            }),
            &denied,
            "worker-a requests an activity",
        ),
    ];
    for (caller, event_type, properties, expected, case) in cases {
        let request = produce_on(event_type, TENANT_A, properties).sent_by(caller);
        assert_eq!(answer(request).await, *expected, "{case}");
    }
}

#[tokio::test]
async fn the_metadata_probe_names_each_roles_own_types() {
    let allowed_in_a = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" }
        ] }] }
    });
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let probe = |event_type| {
        produce_on(
            event_type,
            TENANT_A,
            json!({ "event_type_id": event_type, "owner_tenant_id": TENANT_A }),
        )
    };
    assert_eq!(
        answer(probe(Q).sent_by(&ALICE)).await,
        allowed_in_a,
        "Alice, requested"
    );
    assert_eq!(
        answer(probe(R).sent_by(&ALICE)).await,
        denied,
        "Alice, ready"
    );
    assert_eq!(
        answer(probe(C).sent_by(&ALICE)).await,
        denied,
        "Alice, completed"
    );
    assert_eq!(
        answer(probe(R).sent_by(&WORKER_A)).await,
        allowed_in_a,
        "worker-a, ready"
    );
    assert_eq!(
        answer(probe(C).sent_by(&WORKER_A)).await,
        allowed_in_a,
        "worker-a, completed"
    );
    assert_eq!(
        answer(probe(Q).sent_by(&WORKER_A)).await,
        denied,
        "worker-a, requested"
    );

    let request = topic_view(TOPIC, TENANT_A).sent_by(&ALICE);
    assert_eq!(answer(request).await, allowed_in_a, "Alice views the topic");

    let request = topic_view(TOPIC, TENANT_A).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        allowed_in_a,
        "worker-a views the topic"
    );

    let request = topic_view(OTHER_TOPIC, TENANT_A).sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "Alice views another topic");
}

#[tokio::test]
async fn group_calls_stay_in_the_callers_tenant() {
    let allowed_in_a = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" }
        ] }] }
    });
    let denied = json!({ "decision": false, "context": { "constraints": [] } });
    let group_in =
        |tenant: Uuid| json!({ "owner_tenant_id": tenant, "consumer_group_id": GROUP_ID });

    let request = group_family("define", TENANT_A, json!({})).sent_by(&ALICE);
    assert_eq!(answer(request).await, allowed_in_a, "Alice creates a group");

    let request = group_family("define", TENANT_A, json!({})).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        allowed_in_a,
        "worker-a creates a group"
    );

    let request = group_family("consume", TENANT_A, group_in(TENANT_A)).sent_by(&ALICE);
    assert_eq!(answer(request).await, allowed_in_a, "Alice's group check");

    let request = group_family("consume", TENANT_A, group_in(TENANT_A)).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        allowed_in_a,
        "worker-a's group check"
    );

    let request = group_family("manage", TENANT_A, group_in(TENANT_A)).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed_in_a,
        "Alice manages her group"
    );

    let request = group_family("define", TENANT_B, json!({})).sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "Alice creates a group in B");

    let request = group_family("consume", TENANT_B, group_in(TENANT_B)).sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "Alice checks a group of B");

    let request = group_family("consume", TENANT_A, group_in(TENANT_B)).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "the group's owner tenant is B"
    );
}

/// An employee's alternatives come in the order the policy writes them (its
/// own ready reports, then the tenant's completions); the policy builds a fixed
/// list, never from a map or a set, so the order is stable.
#[tokio::test]
async fn the_consume_scope_gives_each_role_only_its_events() {
    let alices = json!({
        "decision": true,
        "context": { "constraints": [
            { "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" },
                { "op": "eq", "property": "event_type", "value": "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~" },
                { "op": "eq", "property": "owner_id", "value": "11000000-0000-4000-8000-000000000001" }
            ] },
            { "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" },
                { "op": "eq", "property": "event_type", "value": "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~" }
            ] }
        ] }
    });
    let workers = json!({
        "decision": true,
        "context": { "constraints": [
            { "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" },
                { "op": "eq", "property": "event_type", "value": "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~" }
            ] }
        ] }
    });

    let request = consume_scope(TENANT_A).sent_by(&ALICE);
    assert_eq!(answer(request).await, alices, "Alice's JOIN");

    let request = single_type_scope(TENANT_A, R).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        alices,
        "Alice's single-type question"
    );

    let request = consume_scope(TENANT_A).sent_by(&WORKER_A);
    assert_eq!(answer(request).await, workers, "worker-a's JOIN");
}

#[tokio::test]
async fn a_request_outside_the_preamble_is_denied() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });
    let allowed = || tenant_gate("produce", TENANT_A, TENANT_A, false);

    let mut request = allowed().sent_by(&ALICE);
    request.subject.subject_type = None;
    assert_eq!(answer(request).await, denied, "no subject_type");

    let mut request = allowed().sent_by(&ALICE);
    request.subject.subject_type = Some("gts.fabrikam.finance.reports.auditor.v1~".to_owned());
    assert_eq!(answer(request).await, denied, "an unknown subject_type");

    let mut request = allowed().sent_by(&WORKER_A);
    request.subject.properties.clear();
    assert_eq!(answer(request).await, denied, "a worker with no tenant_id");

    let request = Call {
        tenant_context: None,
        ..allowed()
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "no tenant_context");

    let request = Call {
        tenant_context: Some(TenantContext {
            mode: TenantMode::Subtree,
            root_id: Some(TENANT_A),
            barrier_mode: BarrierMode::Respect,
            tenant_status: None,
        }),
        ..allowed()
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "mode subtree");

    let request = Call {
        tenant_context: Some(TenantContext {
            mode: TenantMode::RootOnly,
            root_id: Some(TENANT_A),
            barrier_mode: BarrierMode::Ignore,
            tenant_status: None,
        }),
        ..allowed()
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "barrier_mode ignore");

    let request = Call {
        tenant_context: Some(rooted_at(TENANT_B)),
        ..allowed()
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "root_id of tenant B");

    let request = Call {
        action: "delete",
        ..topic_view(TOPIC, TENANT_A)
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "an action not in the table");

    let request = Call {
        action: "produce",
        ..topic_view(TOPIC, TENANT_A)
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "produce on the topic");

    let request = Call {
        action: "consume",
        ..produce_on(
            Q,
            TENANT_A,
            json!({
                "event_type_id": Q,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": REPORT_SUBJECT_TYPE,
                "owner_id": ALICE.id,
            }),
        )
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "consume on an event type");

    let request = Call {
        resource: SUBSCRIPTION_RESOURCE_TYPE,
        ..allowed()
    }
    .sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "a resource type not in the table"
    );

    let nil_tenant = Persona {
        id: ALICE.id,
        tenant: Uuid::nil(),
        role: EMPLOYEE_ROLE,
    };
    let request = tenant_gate("produce", Uuid::nil(), Uuid::nil(), false).sent_by(&nil_tenant);
    assert_eq!(answer(request).await, denied, "a nil tenant");

    let nil_subject = Persona {
        id: Uuid::nil(),
        tenant: TENANT_A,
        role: EMPLOYEE_ROLE,
    };
    let request = allowed().sent_by(&nil_subject);
    assert_eq!(answer(request).await, denied, "a nil subject id");
}

/// A report read is granted to an employee in her own tenant, constrained to
/// that tenant and to herself as the owner; a worker, and an employee whose
/// context names another tenant, are denied.
#[tokio::test]
async fn a_report_read_is_granted_only_to_its_owner_in_her_own_tenant() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = report_get(TENANT_A, REPORT_ID).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        json!({
            "decision": true,
            "context": { "constraints": [{ "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" },
                { "op": "eq", "property": "owner_id", "value": "11000000-0000-4000-8000-000000000001" }
            ] }] }
        }),
        "Alice reads in A"
    );

    let request = report_get(TENANT_A, REPORT_ID).sent_by(&WORKER_A);
    assert_eq!(answer(request).await, denied, "worker-a reads in A");

    let request = report_get(TENANT_B, REPORT_ID).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "Alice reads with B's context"
    );

    let request = report_get(TENANT_B, REPORT_ID).sent_by(&CARA);
    assert_eq!(
        answer(request).await,
        json!({
            "decision": true,
            "context": { "constraints": [{ "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "b0000000-0000-4000-8000-000000000002" },
                { "op": "eq", "property": "owner_id", "value": "11000000-0000-4000-8000-000000000003" }
            ] }] }
        }),
        "Cara reads in B"
    );
}

/// A report list is granted to an employee in her own tenant, constrained to
/// that tenant and to herself as the owner, the same scope as a read of one
/// report; a worker, and an employee whose context names another tenant, are
/// denied.
#[tokio::test]
async fn a_report_list_is_scoped_to_its_owner_in_her_own_tenant() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = report_list(TENANT_A).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        json!({
            "decision": true,
            "context": { "constraints": [{ "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" },
                { "op": "eq", "property": "owner_id", "value": "11000000-0000-4000-8000-000000000001" }
            ] }] }
        }),
        "Alice lists in A"
    );

    let request = report_list(TENANT_B).sent_by(&CARA);
    assert_eq!(
        answer(request).await,
        json!({
            "decision": true,
            "context": { "constraints": [{ "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "b0000000-0000-4000-8000-000000000002" },
                { "op": "eq", "property": "owner_id", "value": "11000000-0000-4000-8000-000000000003" }
            ] }] }
        }),
        "Cara lists in B"
    );

    let request = report_list(TENANT_A).sent_by(&WORKER_A);
    assert_eq!(answer(request).await, denied, "worker-a lists in A");

    let request = report_list(TENANT_B).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "Alice lists with B's context"
    );
}

/// A report count is granted to an employee in her own tenant, constrained to
/// that tenant alone, so every user's reports of the tenant count; a worker,
/// and an employee whose context names another tenant, are denied.
#[tokio::test]
async fn a_report_count_is_scoped_to_the_callers_own_tenant() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = report_count(TENANT_A).sent_by(&BOB);
    assert_eq!(
        answer(request).await,
        json!({
            "decision": true,
            "context": { "constraints": [{ "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" }
            ] }] }
        }),
        "Bob counts in A"
    );

    let request = report_count(TENANT_B).sent_by(&CARA);
    assert_eq!(
        answer(request).await,
        json!({
            "decision": true,
            "context": { "constraints": [{ "predicates": [
                { "op": "eq", "property": "owner_tenant_id", "value": "b0000000-0000-4000-8000-000000000002" }
            ] }] }
        }),
        "Cara counts in B"
    );

    let request = report_count(TENANT_A).sent_by(&WORKER_A);
    assert_eq!(answer(request).await, denied, "worker-a counts in A");

    let request = report_count(TENANT_B).sent_by(&BOB);
    assert_eq!(answer(request).await, denied, "Bob counts with B's context");
}

/// The report rules answer only the report resource, and each only its own
/// actions: an employee in her own tenant is denied `count` on the topic and
/// on an event type, `get` on the topic, and `delete` on the report resource.
#[tokio::test]
async fn a_report_rule_answers_only_its_own_resource_and_actions() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = report_shaped(TOPIC, "count", TENANT_A).sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "Alice counts the topic");

    let request = report_shaped(Q, "count", TENANT_A).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "Alice counts the requested event type"
    );

    let request = report_shaped(TOPIC, "get", TENANT_A).sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "Alice gets the topic");

    let request = report_shaped(
        "gts.fabrikam.finance.reports.report.v1~",
        "delete",
        TENANT_A,
    )
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "Alice deletes a report");
}

/// A batch answers every item, in request order, and each result equals an
/// independent `evaluate` of the same request (the `evaluate_batch` contract,
/// `authz-resolver-sdk/src/plugin_api.rs`).
#[tokio::test]
async fn a_batch_answers_every_item_in_request_order() {
    let requests = vec![
        report_get(TENANT_A, REPORT_ID).sent_by(&ALICE),
        report_list(TENANT_A).sent_by(&BOB),
        report_count(TENANT_A).sent_by(&ALICE),
    ];
    let batch =
        EvaluationBatchRequest::from_requests(requests.clone(), EvaluationsSemantic::ExecuteAll);

    let responses = ExpensePolicy.evaluate_batch(&batch).await.unwrap();
    assert_eq!(
        serde_json::to_value(&responses).unwrap(),
        json!([
            {
                "decision": true,
                "context": { "constraints": [{ "predicates": [
                    { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" },
                    { "op": "eq", "property": "owner_id", "value": "11000000-0000-4000-8000-000000000001" }
                ] }] }
            },
            {
                "decision": true,
                "context": { "constraints": [{ "predicates": [
                    { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" },
                    { "op": "eq", "property": "owner_id", "value": "11000000-0000-4000-8000-000000000002" }
                ] }] }
            },
            {
                "decision": true,
                "context": { "constraints": [{ "predicates": [
                    { "op": "eq", "property": "owner_tenant_id", "value": "a0000000-0000-4000-8000-000000000001" }
                ] }] }
            }
        ]),
        "the three results, in request order"
    );

    for (request, response) in requests.iter().zip(&responses) {
        let single = ExpensePolicy.evaluate(request.clone()).await.unwrap();
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::to_value(&single).unwrap(),
            "the batch result equals the single evaluation of the same request"
        );
    }
}

/// Under `deny_on_first_deny` a batch stops after the first denial and answers
/// only the evaluated prefix. The policy's denial carries no `deny_reason`, so
/// it does not yet meet the batch contract's `deny_reason.error_code`
/// requirement (`authz-resolver-sdk/src/plugin_api.rs` `evaluate_batch`,
/// `check_batch_results`); fixing work: #6395 (route the denials through
/// `EvaluationResponse::deny` with an error code).
#[tokio::test]
async fn a_batch_stops_after_the_first_denial() {
    let denied = Call {
        action: "delete",
        ..topic_view(TOPIC, TENANT_A)
    }
    .sent_by(&ALICE);
    let admitted = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    let batch = EvaluationBatchRequest::from_requests(
        vec![denied, admitted],
        EvaluationsSemantic::DenyOnFirstDeny,
    );

    let responses = ExpensePolicy.evaluate_batch(&batch).await.unwrap();
    assert_eq!(
        serde_json::to_value(&responses).unwrap(),
        json!([
            { "decision": false, "context": { "constraints": [] } }
        ]),
        "only the first item's denial, the admitted second item unevaluated"
    );
}

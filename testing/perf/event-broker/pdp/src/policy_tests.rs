// Derived from PR #6172 (eb-oop-showcase); keep on merge: the trimmed perf-pdp is the deliverable.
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
    Action, AuthZResolverPluginClient, BarrierMode, EvaluationRequest, EvaluationRequestContext,
    Resource, Subject, TenantContext, TenantMode,
};
use event_broker_sdk::{CONSUMER_GROUP_RESOURCE_TYPE, REQUEST_RESOURCE_TYPE};
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

use super::{PerfPolicy, USER_ROLE, WORKER_ROLE};

const TENANT_A: Uuid = uuid!("00000000-0000-0000-0000-00000000000a");
const TENANT_B: Uuid = uuid!("00000000-0000-0000-0000-00000000000b");

/// The topic every performance event is published to.
const TOPIC: &str = "gts.cf.core.events.topic.v1~cf.perf.events.v1";
/// The event type the suite publishes.
const EVENT: &str = "gts.cf.core.events.event.v1~cf.perf.shape.flat.v1~";
/// The subject type of the suite's events.
const SUBJECT: &str = "gts.cf.core.events.subject.v1~cf.perf.shape.flat.v1~";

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
    role: USER_ROLE,
};
const BOB: Persona = Persona {
    id: uuid!("11000000-0000-4000-8000-000000000002"),
    tenant: TENANT_A,
    role: USER_ROLE,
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
                id: None,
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

/// `root_only` at `tenant`, barriers respected: the context of every call the
/// suite's flows make.
fn rooted_at(tenant: Uuid) -> TenantContext {
    TenantContext {
        mode: TenantMode::RootOnly,
        root_id: Some(tenant),
        barrier_mode: BarrierMode::Respect,
        tenant_status: None,
    }
}

/// `action` on the request resource, rooted at `tenant`, naming `owner`
/// (`tenant_authorized`, `authz.rs`; publish's tenant check, `ingest.rs`).
fn tenant_gate(action: &'static str, tenant: Uuid, owner: Uuid, required: bool) -> Call {
    Call {
        resource: REQUEST_RESOURCE_TYPE,
        action,
        properties: json!({ "owner_tenant_id": owner }),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: required,
        supported_properties: OWNER_TENANT_ONLY,
    }
}

/// `produce` on an event type, rooted at the caller's tenant: publish's type
/// check (`authorize_publish`, `ingest.rs`) when `properties` name the subject
/// type, the metadata produce probe (`MetadataAccess::produce_request`,
/// `authz.rs`) when they do not.
fn produce_on(event_type: &'static str, caller_tenant: Uuid, properties: Value) -> Call {
    Call {
        resource: event_type,
        action: "produce",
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
        properties: json!({ "topic_id": topic, "owner_tenant_id": caller_tenant }),
        tenant_context: Some(rooted_at(caller_tenant)),
        require_constraints: false,
        supported_properties: CONSUME_PROPS,
    }
}

/// JOIN's consume question E (`ConsumeGroup::e_call`, `join_scope.rs`) for an
/// interest in the topic, rooted at `tenant`; also the shape of a stream's
/// scope refresh.
fn consume_scope(tenant: Uuid) -> Call {
    Call {
        resource: TOPIC,
        action: "consume",
        properties: json!({
            "owner_tenant_id": tenant,
            "topic_id": TOPIC,
            "event_type_patterns": ["gts.cf.core.events.event.v1~cf.perf.shape.*"],
            "event_types": [EVENT],
            "event_subject_type_patterns": [SUBJECT],
        }),
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: true,
        supported_properties: CONSUME_PROPS,
    }
}

/// `action` on the consumer-group family, rooted at `tenant`: group create
/// (`create_consumer_group`, `delivery.rs`) with no properties, the group check
/// of an anonymous group (`GroupCheck::new`, `delivery.rs`) with the group's
/// tenant.
fn group_family(action: &'static str, tenant: Uuid, properties: Value) -> Call {
    Call {
        resource: CONSUMER_GROUP_RESOURCE_TYPE,
        action,
        properties,
        tenant_context: Some(rooted_at(tenant)),
        require_constraints: false,
        supported_properties: OWNER_TENANT_ONLY,
    }
}

/// The policy's answer, as the plugin API returns it, in JSON.
async fn answer(request: EvaluationRequest) -> Value {
    let response = PerfPolicy.evaluate(request).await.unwrap();
    serde_json::to_value(&response).unwrap()
}

#[tokio::test]
async fn test_the_tenant_gate_admits_only_the_callers_own_tenant() {
    let allowed = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "00000000-0000-0000-0000-00000000000a" }
        ] }] }
    });
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed,
        "a user produces in its tenant"
    );

    let request = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        allowed,
        "a worker produces in its tenant"
    );

    let request = tenant_gate("consume", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed,
        "a user consumes in its tenant"
    );

    let request = tenant_gate("manage", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed,
        "a user manages in its tenant"
    );

    let request = tenant_gate("produce", TENANT_A, TENANT_B, false).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "the owner tenant is not the caller's"
    );

    let request = tenant_gate("define", TENANT_A, TENANT_A, false).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "define is not a request-resource action"
    );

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
async fn test_a_worker_publishes_unowned_and_foreign_owned_events_in_its_tenant() {
    let allowed = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "00000000-0000-0000-0000-00000000000a" }
        ] }] }
    });
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let unowned = json!({
        "event_type_id": EVENT,
        "owner_tenant_id": TENANT_A,
        "event_subject_type": SUBJECT,
    });
    let request = produce_on(EVENT, TENANT_A, unowned).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        allowed,
        "a worker publishes an unowned event"
    );

    let foreign_owned = json!({
        "event_type_id": EVENT,
        "owner_tenant_id": TENANT_A,
        "event_subject_type": SUBJECT,
        "owner_id": ALICE.id,
    });
    let request = produce_on(EVENT, TENANT_A, foreign_owned).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        allowed,
        "a worker publishes for another owner"
    );

    let other_tenant = json!({
        "event_type_id": EVENT,
        "owner_tenant_id": TENANT_B,
        "event_subject_type": SUBJECT,
    });
    let request = produce_on(EVENT, TENANT_A, other_tenant).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        denied,
        "the event tenant is not the caller's"
    );
}

#[tokio::test]
async fn test_a_user_publishes_only_events_it_owns() {
    let allowed = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "00000000-0000-0000-0000-00000000000a" }
        ] }] }
    });
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let owned = json!({
        "event_type_id": EVENT,
        "owner_tenant_id": TENANT_A,
        "event_subject_type": SUBJECT,
        "owner_id": ALICE.id,
    });
    let request = produce_on(EVENT, TENANT_A, owned).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed,
        "a user publishes its own event"
    );

    let foreign_owned = json!({
        "event_type_id": EVENT,
        "owner_tenant_id": TENANT_A,
        "event_subject_type": SUBJECT,
        "owner_id": BOB.id,
    });
    let request = produce_on(EVENT, TENANT_A, foreign_owned).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "a user publishes for another owner"
    );

    let unowned = json!({
        "event_type_id": EVENT,
        "owner_tenant_id": TENANT_A,
        "event_subject_type": SUBJECT,
    });
    let request = produce_on(EVENT, TENANT_A, unowned).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "a user publishes an unowned event"
    );
}

#[tokio::test]
async fn test_a_user_publish_outside_its_tenant_is_denied() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = produce_on(
        EVENT,
        TENANT_B,
        json!({
            "event_type_id": EVENT,
            "owner_tenant_id": TENANT_B,
            "event_subject_type": SUBJECT,
            "owner_id": ALICE.id,
        }),
    )
    .sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "a user publishes into another tenant"
    );
}

#[tokio::test]
async fn test_a_worker_consume_scope_is_the_whole_tenant() {
    let allowed = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "00000000-0000-0000-0000-00000000000a" }
        ] }] }
    });

    let request = consume_scope(TENANT_A).sent_by(&WORKER_A);
    assert_eq!(
        answer(request).await,
        allowed,
        "a worker reads its whole tenant"
    );
}

#[tokio::test]
async fn test_a_user_consume_scope_is_only_its_own_events() {
    let allowed_owner = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "00000000-0000-0000-0000-00000000000a" },
            { "op": "eq", "property": "owner_id", "value": "11000000-0000-4000-8000-000000000001" }
        ] }] }
    });

    let request = consume_scope(TENANT_A).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed_owner,
        "a user reads only its own events"
    );
}

#[tokio::test]
async fn test_the_topic_metadata_view_is_allowed_in_the_callers_tenant() {
    let allowed = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "00000000-0000-0000-0000-00000000000a" }
        ] }] }
    });

    let request = topic_view(TOPIC, TENANT_A).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed,
        "a user views the topic in its tenant"
    );
}

#[tokio::test]
async fn test_an_event_type_metadata_probe_is_allowed_in_the_callers_tenant() {
    let allowed = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "00000000-0000-0000-0000-00000000000a" }
        ] }] }
    });

    let request = produce_on(
        EVENT,
        TENANT_A,
        json!({ "event_type_id": EVENT, "owner_tenant_id": TENANT_A }),
    )
    .sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed,
        "a user probes the event type in its tenant"
    );
}

#[tokio::test]
async fn test_a_consumer_group_is_defined_and_used_only_in_its_tenant() {
    let allowed = json!({
        "decision": true,
        "context": { "constraints": [{ "predicates": [
            { "op": "eq", "property": "owner_tenant_id", "value": "00000000-0000-0000-0000-00000000000a" }
        ] }] }
    });
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = group_family("define", TENANT_A, json!({})).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed,
        "a user defines a group in its tenant"
    );

    let request =
        group_family("consume", TENANT_A, json!({ "owner_tenant_id": TENANT_A })).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        allowed,
        "a user uses a group in its tenant"
    );

    let request =
        group_family("consume", TENANT_A, json!({ "owner_tenant_id": TENANT_B })).sent_by(&ALICE);
    assert_eq!(
        answer(request).await,
        denied,
        "a user uses a group in another tenant"
    );
}

#[tokio::test]
async fn test_an_unknown_role_or_a_nil_subject_or_tenant_is_denied() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let other = Persona {
        id: ALICE.id,
        tenant: TENANT_A,
        role: "gts.cf.perf.other.v1~",
    };
    let request = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&other);
    assert_eq!(answer(request).await, denied, "an unknown role");

    let nil_id = Persona {
        id: Uuid::nil(),
        tenant: TENANT_A,
        role: USER_ROLE,
    };
    let request = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&nil_id);
    assert_eq!(answer(request).await, denied, "a nil subject id");

    let nil_tenant = Persona {
        id: ALICE.id,
        tenant: Uuid::nil(),
        role: USER_ROLE,
    };
    let request = tenant_gate("produce", TENANT_A, TENANT_A, false).sent_by(&nil_tenant);
    assert_eq!(answer(request).await, denied, "a nil tenant");

    let request = Call {
        tenant_context: None,
        ..tenant_gate("produce", TENANT_A, TENANT_A, false)
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "no tenant context");
}

#[tokio::test]
async fn test_the_barrier_overrides_are_never_granted() {
    let denied = json!({ "decision": false, "context": { "constraints": [] } });

    let request = Call {
        resource: EVENT,
        action: "produce_ignore_barrier",
        properties: json!({ "owner_tenant_id": TENANT_B, "event_type_id": EVENT }),
        tenant_context: Some(rooted_at(TENANT_B)),
        require_constraints: false,
        supported_properties: OWNER_TENANT_ONLY,
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "a publish barrier override");

    let request = Call {
        resource: TOPIC,
        action: "consume_ignore_barrier",
        properties: json!({ "owner_tenant_id": TENANT_B, "topic_id": TOPIC }),
        tenant_context: Some(rooted_at(TENANT_B)),
        require_constraints: false,
        supported_properties: OWNER_TENANT_ONLY,
    }
    .sent_by(&ALICE);
    assert_eq!(answer(request).await, denied, "a JOIN barrier override");
}

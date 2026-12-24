#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: a failed setup or fixture must stop the test at once; `allow`, not \
              `expect`, because not every test in the file unwraps or expects"
)]
use super::payload::*;
use super::test_support::*;
use super::*;
use crate::domain::failure::FailureReason;
use bss_orders_sdk::catalog::OrderState;
use serde_json::{Value, json};
use toolkit_gts::GtsSchema;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    AdmissionFailure, AdmissionFailureReason, GtsId, GtsIdPattern, GtsTypeId, ListEntitiesRequest,
    PlatformTypesRegistryApiExt, PublisherContext, ReadOptions, ReconcileOutcome, ReconcileStop,
};

fn rooted<K: EventKind>(summary: OrderSummary, detail: K) -> OrderEvent<K> {
    OrderEvent::rooted(RootTenant(u(1)), summary, detail)
}

/// The Orders publication carries the whole event contract: the topic instance, the abstract
/// family base and the eleven final types, declared to the crate's collector. A document left out
/// of the collector would be missing here even while the process-wide inventory still lists it.
#[test]
fn the_orders_manifest_carries_the_event_contract() {
    let manifest = orders_manifest();
    let ids: Vec<&str> = manifest
        .documents()
        .iter()
        .map(|(id, _)| id.as_ref())
        .collect();
    for id in [TOPIC, EVENT_BASE, ORDER_SUBJECT_TYPE]
        .into_iter()
        .chain(EVENT_TYPE_IDS)
    {
        assert!(ids.contains(&id), "{id} is published: {ids:?}");
    }
    assert_eq!(manifest.publisher_name(), "bss-orders");
}

/// Event Broker and Orders publish concurrently, as the runtime runs their publications, and the
/// real registry admits the Orders contract on top of the broker's bases: the listed documents are
/// exactly the ones `schema` builds, with the traits Event Broker reads (DESIGN §4.7).
#[tokio::test]
async fn the_real_registry_admits_and_resolves_the_event_contract() {
    let registry = admitted_registry().await;
    let platform = registry.platform();
    let ctx = PlatformSecurityContext::outbound_marker();
    let subject = platform
        .get_type_schema(
            &ctx,
            &GtsTypeId::try_new(ORDER_SUBJECT_TYPE).unwrap(),
            ReadOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(subject.type_id.as_ref(), ORDER_SUBJECT_TYPE);

    let family = GtsIdPattern::try_new(&format!("{EVENT_BASE}*")).unwrap();
    let schemas = platform
        .list_type_schemas(&ctx, ListEntitiesRequest::matching(family))
        .await
        .unwrap();
    let mut listed: Vec<&str> = schemas.iter().map(|s| s.type_id.as_ref()).collect();
    listed.sort_unstable();
    let mut expected = vec![EVENT_BASE];
    expected.extend(EVENT_TYPE_IDS);
    expected.sort_unstable();
    assert_eq!(
        listed, expected,
        "the family base and the eleven final types"
    );
    for schema in &schemas {
        let id = schema.type_id.as_ref();
        if id == EVENT_BASE {
            assert_eq!(
                schema.effective_traits,
                Some(json!({"allowed_subject_types": [], "partition_key": "/subject_tenant"})),
                "the abstract family base declares no publishable traits"
            );
            assert_eq!(schema.content, Some(schema::abstract_base()), "{id}");
        } else {
            let uri = format!("gts://{id}");
            let final_types = schema::final_types();
            let matches: Vec<&Value> = final_types
                .iter()
                .filter(|document| document["$id"] == uri.as_str())
                .collect();
            let [expected] = matches.as_slice() else {
                panic!("exactly one final type for {id}, got {matches:#?}");
            };
            assert_eq!(schema.content.as_ref(), Some(*expected), "{id}");
            assert_eq!(
                schema.effective_traits,
                Some(json!({
                    "topic": TOPIC,
                    "partition_key": PARTITION_KEY,
                    "allowed_subject_types": [ORDER_SUBJECT_TYPE],
                })),
                "{id}"
            );
        }
    }

    let topics = platform
        .list_instances(
            &ctx,
            ListEntitiesRequest::matching(GtsIdPattern::try_new(TOPIC).unwrap()),
        )
        .await
        .unwrap();
    let [topic] = topics.as_slice() else {
        panic!("exactly the Orders topic, got {topics:#?}");
    };
    assert_eq!(topic.id.as_ref(), TOPIC);
    assert_eq!(
        topic.content,
        Some(json!({
            "id": TOPIC,
            "description": "Orders internal lifecycle events: platform-root tenancy, one partition stream per order (D-95, D-200).",
            "retention": null,
        }))
    );
}

/// The real registry validates what a publication carries, which the inventory-seeded double
/// never did: a topic instance that does not conform to the broker's topic type is refused.
#[tokio::test]
async fn the_real_registry_refuses_a_nonconforming_contract() {
    let registry = admitted_registry().await;
    let topic = GtsId::try_new("gts.cf.core.events.topic.v1~cf.bss.orders.invalid.v1").unwrap();
    let error = registry
        .publish(
            PublisherContext {
                name: "bss-orders-invalid".to_owned(),
                version: "0.1.0".parse().unwrap(),
            },
            &[(topic.clone(), json!({"id": topic.as_ref(), "retention": 7}))],
        )
        .await
        .expect_err("a nonconforming topic instance is refused");
    // The refusal is the registry's judgement of this instance, not a deadline or read failure.
    let report = error
        .report()
        .expect("a reconciled refusal carries its report");
    assert_eq!(report.stop, ReconcileStop::Completed, "{report:?}");
    let Some(ReconcileOutcome::Rejected(cause)) = report.outcomes.get(&topic) else {
        panic!("the topic instance is rejected: {report:?}");
    };
    let failure = AdmissionFailure::from_canonical(cause)
        .unwrap_or_else(|| panic!("an admission failure: {cause:?}"));
    assert_eq!(
        failure.reason,
        AdmissionFailureReason::InvalidValue,
        "{failure:?}"
    );
}

/// The envelope mapping of §4.4: type, root tenant, source, canonical order-UUID subject.
#[test]
fn typed_events_map_the_envelope_exactly() {
    let order = Uuid::parse_str("0b6f0c52-6b0e-4ad8-9f5d-0c2b0d6a1e9f").unwrap();
    let event = rooted(
        summary(order, 2, OrderState::Submitted),
        OrderSubmitted {
            lines: vec![LineRef { line_id: u(5) }],
            acceptance: None,
        },
    );
    assert_eq!(
        OrderEvent::<OrderSubmitted>::TYPE_ID,
        "gts.cf.core.events.event.v1~cf.bss.orders.event.v1~cf.bss.orders.submitted.v1~"
    );
    assert_eq!(SOURCE, "bss-orders");
    assert_eq!(ORDER_SUBJECT_TYPE, "gts.cf.bss.orders.order.v1~");
    assert_eq!(event.subject(), "0b6f0c52-6b0e-4ad8-9f5d-0c2b0d6a1e9f");
    assert_eq!(
        event.tenant_id(),
        Some(u(1)),
        "root, never a business tenant axis"
    );
    let data = serde_json::to_value(&event).unwrap();
    assert_eq!(data["orderId"], json!(event.subject()));
    assert!(
        data.get("tenant_id").is_none() && data.get("tenant").is_none(),
        "envelope tenancy is not business data"
    );
    assert_eq!(data["orderVersion"], json!(2));
    assert_eq!(data["state"], json!("submitted"));
    assert_eq!(data["correlationId"], json!(u(77)));
    assert!(data.get("contractId").is_none() && data.get("externalReference").is_none());
    for (id, name) in EVENT_TYPE_IDS.iter().zip([
        "submitted",
        "approved",
        "rejected",
        "amended",
        "held",
        "resumed",
        "cancelled",
        "expired",
        "completed",
        "fulfillment_failed",
        "acceptance_recorded",
    ]) {
        assert_eq!(*id, format!("{EVENT_BASE}cf.bss.orders.{name}.v1~"));
        assert!(id.starts_with(&EVENT_TYPE_WILDCARD[..EVENT_TYPE_WILDCARD.len() - 1]));
    }
    assert!(RootTenant::resolved(Uuid::nil()).is_none());
}

/// Every event's `data` names exactly the members its schema closes over.
#[test]
fn schemas_close_over_exactly_the_serialized_members() {
    let documents = schema::final_types();
    assert_eq!(documents.len(), 11);
    let common = &schema::abstract_base()["allOf"][1]["properties"]["data"];
    // The ordinary and forced failure maxima both validate against the failure document.
    let document_of = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 9, 10];
    for (index, (name, data)) in document_of.iter().zip(encoded_max_events(u(9)).iter()) {
        let document = &documents[*index];
        let data: Value = serde_json::from_slice(data).unwrap();
        let narrowing = &document["allOf"][1]["properties"]["data"];
        assert_eq!(narrowing["additionalProperties"], json!(false), "{name}");
        let declared: std::collections::BTreeSet<&str> = narrowing["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        for key in data.as_object().unwrap().keys() {
            assert!(
                declared.contains(key.as_str()),
                "{name} serializes undeclared {key}"
            );
        }
        for key in common["properties"].as_object().unwrap().keys() {
            assert!(
                declared.contains(key.as_str()),
                "{name} closes off common {key}"
            );
        }
        assert_eq!(document["x-gts-final"], json!(true));
    }
    // Ordinary or forced (D-182) evidence; the reason coupling is Orders' own rule.
    assert_eq!(
        documents[9]["allOf"][1]["properties"]["data"]["properties"]["compensationEvidence"]
            ["oneOf"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

/// The published state enums are built from the generated tokens and keep their published
/// spelling and order (catalog order for `state`; row 21's sources for the hold pair), so the
/// registered GTS documents stay byte-identical. `HOLDABLE_STATES` is row 21's `from_states`.
#[test]
fn published_state_enums_keep_their_registered_tokens() {
    let all = json!([
        "draft",
        "submitted",
        "pending_approval",
        "approved",
        "in_fulfillment",
        "on_hold",
        "completed",
        "rejected",
        "cancelled",
        "fulfillment_failed",
        "expired"
    ]);
    let holdable = json!([
        "submitted",
        "pending_approval",
        "approved",
        "in_fulfillment"
    ]);
    let common = &schema::abstract_base()["allOf"][1]["properties"]["data"];
    assert_eq!(
        common["properties"]["state"],
        json!({"type": "string", "enum": all})
    );
    let data_of = |id: &str| {
        schema::final_types()
            .into_iter()
            .find(|d| d["$id"] == json!(format!("gts://{id}")))
            .unwrap()["allOf"][1]["properties"]["data"]["properties"]
            .clone()
    };
    let holdable_schema = json!({"type": "string", "enum": holdable});
    assert_eq!(
        data_of(OrderHeld::TYPE_ID)["previousState"],
        holdable_schema
    );
    assert_eq!(
        data_of(OrderResumed::TYPE_ID)["restoredState"],
        holdable_schema
    );
    let catalog: Value = serde_json::from_str(include_str!(
        "../../../../orders-sdk/contracts/catalog.json"
    ))
    .unwrap();
    let row_21 = catalog["source_transition_rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["row"] == json!(21))
        .unwrap();
    assert_eq!(row_21["trigger"], json!("hold"));
    let tokens: Vec<&str> = HOLDABLE_STATES.iter().map(|s| s.token()).collect();
    assert_eq!(json!(tokens), row_21["from_states"]);
    assert_eq!(json!(tokens), holdable);
}

/// §4.4/§6: the largest event of every type at the 200-line cap, with worst-case JSON text,
/// fits the data budget that leaves the envelope reserve inside 64 KiB.
#[test]
fn maximal_events_at_the_line_cap_fit_the_envelope_budget() {
    for (name, data) in encoded_max_events(u(9)) {
        assert!(
            data.len() <= max_data_bytes(),
            "{name}: {} > {}",
            data.len(),
            max_data_bytes()
        );
        admit_data_len(data.len()).unwrap();
    }
    assert!(admit_data_len(max_data_bytes()).is_ok());
    assert!(matches!(
        admit_data_len(max_data_bytes() + 1),
        Err(EventEnqueueError::TooLarge { .. })
    ));
}

/// `MAX_ENVELOPE_BYTES` is the toolkit outbox's own payload limit.
#[test]
fn the_envelope_limit_is_the_toolkit_payload_limit() {
    let record = |n| {
        toolkit_db::outbox::Record::to(QUEUE, 0)
            .payload(vec![b'x'; n], "application/json")
            .build()
    };
    assert!(record(MAX_ENVELOPE_BYTES).is_ok());
    assert!(record(MAX_ENVELOPE_BYTES + 1).is_err());
}

/// Each §4.4 row rule refuses before enqueue.
#[test]
fn event_contract_rules_refuse_malformed_events() {
    let bad = |event: Result<(), EventContractError>| assert!(event.is_err());
    let ok = |event: Result<(), EventContractError>| event.unwrap();
    let s = |state| summary(u(9), 3, state);
    // Summary rules.
    let mut nil = s(OrderState::Submitted);
    nil.payer_tenant_id = Uuid::nil();
    let lines = || OrderSubmitted {
        lines: vec![LineRef { line_id: u(5) }],
        acceptance: None,
    };
    bad(rooted(nil, lines()).validate());
    let mut foreign = s(OrderState::Submitted);
    foreign.category = "gts.cf.bss.other.category.v1~x".into();
    bad(rooted(foreign, lines()).validate());
    let mut long = s(OrderState::Submitted);
    long.external_reference = Some("x".repeat(MAX_EXTERNAL_REFERENCE_CHARS + 1));
    bad(rooted(long, lines()).validate());
    ok(rooted(s(OrderState::Submitted), lines()).validate());
    // Resulting state must be the row's.
    bad(rooted(s(OrderState::Approved), lines()).validate());
    // Lines: none, duplicated, over the cap.
    bad(rooted(
        s(OrderState::Submitted),
        OrderSubmitted {
            lines: vec![],
            acceptance: None,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Submitted),
        OrderSubmitted {
            lines: vec![LineRef { line_id: u(5) }, LineRef { line_id: u(5) }],
            acceptance: None,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Submitted),
        OrderSubmitted {
            lines: (0..=MAX_LINES as u128)
                .map(|i| LineRef {
                    line_id: u(100 + i),
                })
                .collect(),
            acceptance: None,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Submitted),
        OrderSubmitted {
            lines: vec![LineRef { line_id: u(5) }],
            acceptance: Some(SubmitAcceptance {
                accepted_version: 2,
                accepted_at: at(),
            }),
        },
    )
    .validate());
    // Approval and rejection.
    bad(rooted(
        s(OrderState::Approved),
        OrderApproved {
            deciding_authority: "a".into(),
            approved_version: 2,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Approved),
        OrderApproved {
            deciding_authority: "\u{e9}".into(),
            approved_version: 3,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Rejected),
        OrderRejected {
            deciding_authority: "a".into(),
            denial_reason: "bad\u{7}".into(),
        },
    )
    .validate());
    // Amendment ordering.
    bad(rooted(
        s(OrderState::Submitted),
        OrderAmended {
            supersedes_version: 3,
        },
    )
    .validate());
    ok(rooted(
        s(OrderState::Submitted),
        OrderAmended {
            supersedes_version: 1,
        },
    )
    .validate());
    // Rows 18-20 all end in `submitted`.
    for state in [
        OrderState::PendingApproval,
        OrderState::Approved,
        OrderState::Draft,
    ] {
        bad(rooted(
            s(state),
            OrderAmended {
                supersedes_version: 2,
            },
        )
        .validate());
    }
    // Hold/resume states.
    bad(rooted(
        s(OrderState::OnHold),
        OrderHeld {
            previous_state: OrderState::Completed,
            hold_reason: None,
        },
    )
    .validate());
    ok(rooted(
        s(OrderState::OnHold),
        OrderHeld {
            previous_state: OrderState::InFulfillment,
            hold_reason: None,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Approved),
        OrderResumed {
            restored_state: OrderState::Submitted,
        },
    )
    .validate());
    // Row 21 holds only submitted/pending_approval/approved/in_fulfillment, so a draft is
    // never held and never restored (01 §4.3 rows 21-22).
    bad(rooted(
        s(OrderState::OnHold),
        OrderHeld {
            previous_state: OrderState::Draft,
            hold_reason: None,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Draft),
        OrderResumed {
            restored_state: OrderState::Draft,
        },
    )
    .validate());
    for state in crate::infra::events::payload::HOLDABLE_STATES {
        ok(rooted(
            s(OrderState::OnHold),
            OrderHeld {
                previous_state: state,
                hold_reason: None,
            },
        )
        .validate());
        ok(rooted(
            s(state),
            OrderResumed {
                restored_state: state,
            },
        )
        .validate());
    }
}

/// The cancellation, expiry, completion, failure and acceptance row rules.
#[test]
fn terminal_and_acceptance_rules_refuse_malformed_events() {
    let bad = |event: Result<(), EventContractError>| assert!(event.is_err());
    let ok = |event: Result<(), EventContractError>| event.unwrap();
    let s = |state| summary(u(9), 3, state);
    // Cancel: reason mandatory; forced evidence never.
    bad(rooted(
        s(OrderState::Cancelled),
        OrderCancelled {
            cancelling_actor: "a".into(),
            cancel_reason: String::new(),
            compensation_evidence: None,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Cancelled),
        OrderCancelled {
            cancelling_actor: "a".into(),
            cancel_reason: "r".into(),
            compensation_evidence: Some(forced_evidence(1)),
        },
    )
    .validate());
    // Expiry policy evidence.
    bad(rooted(
        s(OrderState::Expired),
        OrderExpired {
            expired_state: OrderState::InFulfillment,
            ttl: "P1D".into(),
            ttl_policy_id: u(1),
            ttl_policy_revision: 1,
            platform_policy_revision: 1,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Expired),
        OrderExpired {
            expired_state: OrderState::Draft,
            ttl: "1 day".into(),
            ttl_policy_id: u(1),
            ttl_policy_revision: 1,
            platform_policy_revision: 1,
        },
    )
    .validate());
    // Completion mapping distinctness.
    bad(rooted(
        s(OrderState::Completed),
        OrderCompleted {
            lines: vec![
                LineSubscription {
                    line_id: u(5),
                    subscription_id: u(7),
                },
                LineSubscription {
                    line_id: u(6),
                    subscription_id: u(7),
                },
            ],
        },
    )
    .validate());
    // Failure: forced reason/evidence only with operator-forced-unreconciled (D-182).
    let failed = |reason, forced: Option<&str>, evidence| OrderFulfillmentFailed {
        failure_reason: reason,
        forced_reason: forced.map(str::to_owned),
        compensation_evidence: evidence,
    };
    ok(rooted(
        s(OrderState::FulfillmentFailed),
        failed(FailureReason::MarketDivergence, None, ordinary_evidence(1)),
    )
    .validate());
    bad(rooted(
        s(OrderState::FulfillmentFailed),
        failed(
            FailureReason::MarketDivergence,
            Some("x"),
            ordinary_evidence(1),
        ),
    )
    .validate());
    bad(rooted(
        s(OrderState::FulfillmentFailed),
        failed(FailureReason::MarketDivergence, None, forced_evidence(1)),
    )
    .validate());
    bad(rooted(
        s(OrderState::FulfillmentFailed),
        failed(
            FailureReason::OperatorForcedUnreconciled,
            None,
            forced_evidence(1),
        ),
    )
    .validate());
    let mut same_operator = forced_evidence(1);
    same_operator
        .operator_attestation
        .as_mut()
        .unwrap()
        .approved_by = u(91);
    bad(rooted(
        s(OrderState::FulfillmentFailed),
        failed(
            FailureReason::OperatorForcedUnreconciled,
            Some("x"),
            same_operator,
        ),
    )
    .validate());
    let mut remains = ordinary_evidence(1);
    remains.no_active_subscription_remains = Assertion::Known(false);
    bad(rooted(
        s(OrderState::FulfillmentFailed),
        failed(FailureReason::LineExecutionFailed, None, remains),
    )
    .validate());
    // Acceptance: post-draft version, live state.
    bad(rooted(
        s(OrderState::Approved),
        OrderAcceptanceRecorded {
            accepted_version: 1,
            accepted_at: at(),
            recording_actor: "a".into(),
            requirement_source: RequirementSource::Seller,
        },
    )
    .validate());
    bad(rooted(
        s(OrderState::Completed),
        OrderAcceptanceRecorded {
            accepted_version: 2,
            accepted_at: at(),
            recording_actor: "a".into(),
            requirement_source: RequirementSource::Seller,
        },
    )
    .validate());
    // Row 25 records the current immutable version only (`accepted_version =
    // expected_version` under the final version check); a predecessor is refused.
    let acceptance = |accepted_version| OrderAcceptanceRecorded {
        accepted_version,
        accepted_at: at(),
        recording_actor: "a".into(),
        requirement_source: RequirementSource::Contract,
    };
    bad(rooted(s(OrderState::Approved), acceptance(2)).validate());
    bad(rooted(s(OrderState::Approved), acceptance(4)).validate());
    ok(rooted(s(OrderState::Approved), acceptance(3)).validate());
}

/// Wire tokens are the registered ones (closed enumerations), and evidence keeps stored names.
#[test]
fn closed_enumerations_and_evidence_use_registered_tokens() {
    for reason in FailureReason::ALL {
        assert_eq!(serde_json::to_value(reason).unwrap(), json!(reason.token()));
        assert_eq!(FailureReason::from_token(reason.token()), Some(reason));
    }
    assert_eq!(
        serde_json::to_value(RequirementSource::PlatformDefault).unwrap(),
        json!("platform_default")
    );
    let forced = serde_json::to_value(forced_evidence(1)).unwrap();
    assert_eq!(forced["at_sale_facts_emitted"], json!("unknown"));
    assert_eq!(forced["no_active_subscription_remains"], json!("unknown"));
    assert_eq!(forced["operator_attestation"]["requested_by"], json!(u(91)));
    let ordinary = serde_json::to_value(ordinary_evidence(0)).unwrap();
    assert!(ordinary.get("operator_attestation").is_none());
    assert_eq!(ordinary["no_active_subscription_remains"], json!(true));
}

/// A producer refusal keeps the SDK error as its source, so a caller walking the chain reaches
/// the SDK error and whatever it keeps in turn.
#[test]
fn a_producer_refusal_keeps_the_sdk_error_as_its_source() {
    use std::error::Error as _;

    let refused = EventEnqueueError::Producer(EventBrokerError::Internal("probe".to_owned()));

    let Some(source) = refused.source() else {
        panic!("expected a source, got {refused:?}");
    };
    let Some(sdk) = source.downcast_ref::<EventBrokerError>() else {
        panic!("expected an EventBrokerError source, got {source:?}");
    };
    assert_eq!(
        (sdk.kind(), sdk.to_string().as_str()),
        ("Internal", "internal: probe")
    );
}

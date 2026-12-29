//! A fact's node: its type, payload, origin and record; and a stored node read
//! back as a fact.

use construct_sdk::gts::PROFILE_ROOT_TYPE;
use construct_sdk::linked_schema::SchemaPrefix;
use graph_storage_sdk::models::{ElementEnvelope, GraphRevision, NodeSpec, NodeView, Subject};
use proptest::prelude::*;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::fact::{fact_node, fact_of, forgotten_node, stored_fact_of};
use crate::domain::error::DomainError;
use crate::domain::plan::{Change, NodeKey, Origin, Plan, Property, Step};
use crate::domain::profile::Category;
use crate::domain::profile_read::{OriginKind, SourceRecord};
use crate::test_support::{
    add_entity, add_value, by_a_person, connector_plan, remove_entity, replace_property,
};

fn project_type() -> String {
    Category::PROJECT.type_id(&SchemaPrefix::of(Uuid::nil()))
}

fn now() -> OffsetDateTime {
    OffsetDateTime::parse("2026-10-20T12:00:00Z", &Rfc3339).unwrap()
}

fn skills() -> Value {
    json!({ "name": "Rust" })
}

fn node_of(plan: &Plan) -> NodeSpec {
    fact_node(
        plan,
        &plan.steps[0],
        now(),
        crate::domain::profile::profile_schema(),
        &SchemaPrefix::of(plan.subject_id),
        None,
    )
    .expect("a fact node")
    .expect("a step that stores a fact")
}

fn internal(result: Result<Option<NodeSpec>, DomainError>) -> String {
    match result {
        Err(DomainError::Internal(message)) => message,
        other => panic!("an internal error, got {other:?}"),
    }
}

#[test]
fn a_records_fact_names_the_connector_its_record_and_when_it_was_observed() {
    let plan = connector_plan(vec![add_value("project", "project", skills())]);

    let node = node_of(&plan);

    assert_eq!(
        node.type_id,
        Category::PROJECT.type_id(&SchemaPrefix::of(plan.subject_id))
    );
    assert_eq!(node.expected_version, Some(0), "claims its new key");
    let payload = node.payload.unwrap();
    assert_eq!(payload["project"], skills());
    assert_eq!(
        payload["origin"]["produced_by"]["subject_id"],
        "connector-a"
    );
    assert_eq!(
        payload["origin"]["method"],
        construct_sdk::gts::CHAT_MESSAGE_TYPE
    );
    assert_eq!(payload["origin"]["produced_at"], "1970-01-01T00:00:00Z");
    assert_eq!(
        payload["record"],
        json!({ "connector": "connector-a", "provenance": "chat_engine/thread-42/msg-7", "version": "v1" })
    );
    assert_eq!(
        payload["learned"],
        json!([{ "tool": "connector-a", "message": "chat_engine/thread-42/msg-7", "record": payload["record"] }])
    );
    // The fact, its origin, where it was learned and the record.
    assert_eq!(payload.as_object().unwrap().len(), 4);
}

#[test]
fn a_confidence_is_stored_as_the_decimal_the_model_gave() {
    for (given, stored) in [
        (0.9_f32, json!(0.9)),
        (0.1, json!(0.1)),
        (0.3, json!(0.3)),
        (0.7, json!(0.7)),
        (0.0, json!(0.0)),
        (1.0, json!(1.0)),
    ] {
        let mut plan = connector_plan(vec![add_value("project", "project", skills())]);
        plan.steps[0].confidence = Some(given);

        let payload = node_of(&plan).payload.unwrap();

        assert_eq!(payload["origin"]["confidence"], stored, "{given}");
    }
}

#[test]
fn a_confidence_that_is_no_finite_number_is_a_defect() {
    for given in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut plan = connector_plan(vec![add_value("project", "project", skills())]);
        plan.steps[0].confidence = Some(given);

        let message = internal(fact_node(
            &plan,
            &plan.steps[0],
            now(),
            crate::domain::profile::profile_schema(),
            &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
            None,
        ));

        assert!(message.contains("confidence"), "{given}: {message}");
    }
}

#[test]
fn an_agents_fact_names_the_subject_and_the_agent_as_model() {
    let agent = Uuid::new_v4();
    let mut plan = connector_plan(vec![add_value("me", "me", json!({ "name": "Ada" }))]);
    plan.origin = Origin::Agent { agent };

    let payload = node_of(&plan).payload.unwrap();

    assert_eq!(
        payload["origin"]["produced_by"]["subject_id"],
        plan.subject_id.to_string()
    );
    assert_eq!(payload["origin"]["method"], "mcp.manage_facts");
    assert_eq!(payload["origin"]["model"], agent.to_string());
    assert_eq!(payload["origin"]["produced_at"], "2026-10-20T12:00:00Z");
    assert!(payload.get("record").is_none());
}

#[test]
fn a_persons_fact_names_the_person_and_a_step_without_confidence_stores_none() {
    let reviewer = Uuid::new_v4();
    let administrator = Uuid::new_v4();
    for (origin, who, method) in [
        (Origin::Reviewer { reviewer }, reviewer, "review.correction"),
        (
            Origin::Administrator { administrator },
            administrator,
            "admin.edit",
        ),
    ] {
        let plan = by_a_person(
            connector_plan(vec![add_value("me", "me", json!({ "name": "Ada" }))]),
            origin,
        );

        let node = node_of(&plan);

        assert_eq!(
            node.type_id,
            Category::ME.type_id(&SchemaPrefix::of(plan.subject_id))
        );
        let payload = node.payload.unwrap();
        assert_eq!(
            payload["origin"]["produced_by"]["subject_id"],
            who.to_string()
        );
        assert_eq!(payload["origin"]["method"], method);
        assert!(payload["origin"].get("confidence").is_none());
        assert_eq!(payload["learned"], json!([{ "tool": method }]));
        // The fact, its origin and where it was learned.
        assert_eq!(payload.as_object().unwrap().len(), 3);
    }
}

fn record(provenance: &str) -> Value {
    json!({ "connector": "connector-a", "provenance": provenance, "version": "v1" })
}

/// Where a node was learned from the record `provenance` of connector-a.
fn place(provenance: &str) -> Value {
    json!({ "tool": "connector-a", "message": provenance, "record": record(provenance) })
}

const THIS: &str = "chat_engine/thread-42/msg-7";

/// The payload `plan`'s fact writes in place over a stored node that holds `stored`.
fn written_over(plan: &Plan, stored: Value) -> Value {
    let Change::AddEntity {
        key,
        owner,
        properties,
    } = &plan.steps[0].change
    else {
        panic!("a plan that adds a fact");
    };
    let step = Step {
        change: Change::ReplaceEntity {
            old: key.clone(),
            key: key.clone(),
            owner: owner.clone(),
            properties: properties.clone(),
        },
        ..plan.steps[0].clone()
    };
    let node = fact_node(
        plan,
        &step,
        now(),
        crate::domain::profile::profile_schema(),
        &SchemaPrefix::of(plan.subject_id),
        Some(&view(&project_type(), Some(stored))),
    )
    .expect("a fact node")
    .expect("a step that stores a fact");
    assert_eq!(node.expected_version, None, "written in place");
    node.payload.unwrap()
}

#[test]
fn a_record_written_in_place_is_learned_newest_after_what_the_node_was_learned_from() {
    let person = json!({ "tool": "review.correction" });
    let plan = connector_plan(vec![add_value("project", "project", skills())]);

    let payload = written_over(
        &plan,
        json!({ "project": skills(), "learned": [person, place("msg-1")] }),
    );

    assert_eq!(
        payload["learned"],
        json!([person, place("msg-1"), place(THIS)])
    );
    let read = stored_fact_of(
        crate::domain::profile::profile_schema(),
        &view(&project_type(), Some(payload)),
    )
    .expect("a stored fact");
    assert_eq!(
        read.sources
            .value_from
            .as_ref()
            .map(|r| r.provenance.as_str()),
        Some(THIS),
        "the record that replaced the value wrote it"
    );
}

#[test]
fn a_node_keeps_the_newest_places_it_was_learned_and_drops_the_oldest() {
    let max = construct_sdk::linked_schema::LEARNED_MAX;
    let plan = connector_plan(vec![add_value("project", "project", skills())]);
    let places = |range: std::ops::Range<usize>| {
        Value::Array(range.map(|n| place(&format!("msg-{n}"))).collect())
    };

    let full = written_over(
        &plan,
        json!({ "project": skills(), "learned": places(1..max) }),
    );
    let over = written_over(
        &plan,
        json!({ "project": skills(), "learned": places(0..max) }),
    );
    let mut marked = vec![json!({ "tool": "admin.edit" })];
    marked.extend(places(1..max).as_array().unwrap().iter().cloned());
    let over_a_mark = written_over(&plan, json!({ "project": skills(), "learned": marked }));

    assert_eq!(full["learned"].as_array().unwrap().len(), max);
    assert_eq!(full["learned"][0], place("msg-1"));
    let kept = over["learned"].as_array().unwrap();
    assert_eq!(kept.len(), max);
    assert_eq!(kept[0], place("msg-1"), "the oldest goes");
    assert_eq!(kept[max - 1], place(THIS));
    let kept = over_a_mark["learned"].as_array().unwrap();
    assert_eq!(kept.len(), max);
    assert_eq!(
        kept[0],
        json!({ "tool": "admin.edit" }),
        "a person's mark stays"
    );
    assert_eq!(kept[1], place("msg-2"), "the oldest record goes instead");
}

#[test]
fn a_nodes_sources_are_the_records_it_was_learned_from_and_any_persons_write_marks_it() {
    let legacy = json!({ "tool": "connector-a", "message": "msg-1" });
    for (stored, records, person_mark) in [
        (
            json!({ "record": record("msg-1"), "learned": [legacy] }),
            vec!["msg-1"],
            false,
        ),
        (
            json!({ "record": record(THIS), "learned": [place(THIS), place("msg-1"), place(THIS)] }),
            vec![THIS, "msg-1"],
            false,
        ),
        (
            json!({ "record": record(THIS), "learned": [place("msg-1")] }),
            vec!["msg-1", THIS],
            false,
        ),
        (
            json!({ "learned": [{ "tool": "mcp.manage_facts" }, place("msg-1")] }),
            vec!["msg-1"],
            true,
        ),
        (
            json!({ "learned": [place("msg-1"), { "tool": "review.correction" }] }),
            vec!["msg-1"],
            true,
        ),
        (
            json!({ "learned": [{ "tool": "admin.edit" }] }),
            vec![],
            true,
        ),
        (json!({ "learned": [legacy] }), vec![], false),
    ] {
        let mut payload = stored.clone();
        payload["project"] = skills();
        payload["origin"] = json!({ "method": "admin.edit" });

        let fact = stored_fact_of(
            crate::domain::profile::profile_schema(),
            &view(&project_type(), Some(payload)),
        )
        .expect("a stored fact");

        let provenances: Vec<&str> = fact
            .sources
            .records
            .iter()
            .map(|r| r.provenance.as_str())
            .collect();
        assert_eq!(provenances, records, "{stored}");
        assert_eq!(fact.sources.person_mark, person_mark, "{stored}");
    }
}

#[test]
fn a_forgotten_record_leaves_the_places_it_was_learned_and_the_last_write_it_made() {
    let msg_1 = SourceRecord {
        connector: "connector-a".to_owned(),
        provenance: "msg-1".to_owned(),
        version: "v1".to_owned(),
    };
    let forget = |stored: Value| {
        forgotten_node(
            &view(&project_type(), Some(stored)),
            std::slice::from_ref(&msg_1),
        )
        .map(|node| node.payload.unwrap())
    };
    let elsewhere = json!({ "tool": "connector-b", "message": "msg-1" });

    let other = forget(json!({
        "project": skills(),
        "record": record("msg-2"),
        "learned": [place("msg-1"), place("msg-2")],
    }))
    .expect("a node learned from the record");
    let last = forget(json!({
        "project": skills(),
        "origin": { "method": construct_sdk::gts::CHAT_MESSAGE_TYPE },
        "record": record("msg-1"),
        "learned": [{ "tool": "mcp.manage_facts" }, { "tool": "connector-a", "message": "msg-1" }, elsewhere],
    }))
    .expect("a node from before places named records whose last write was the record");
    let only_last = forget(json!({
        "project": skills(),
        "record": record("msg-1"),
        "learned": [{ "tool": "admin.edit" }],
    }))
    .expect("a node whose last write alone names the record");
    let unnamed = forget(json!({
        "project": skills(),
        "record": record("msg-2"),
        "learned": [place("msg-2")],
    }));

    assert_eq!(other["learned"], json!([place("msg-2")]));
    assert_eq!(other["record"], record("msg-2"));
    assert_eq!(other["project"], skills());
    assert!(last.get("record").is_none(), "{last}");
    assert_eq!(
        last["learned"],
        json!([{ "tool": "mcp.manage_facts" }, elsewhere])
    );
    assert!(only_last.get("record").is_none(), "{only_last}");
    assert_eq!(only_last["learned"], json!([{ "tool": "admin.edit" }]));
    assert_eq!(unnamed, None);
    let read = stored_fact_of(
        crate::domain::profile::profile_schema(),
        &view(&project_type(), Some(last)),
    )
    .expect("a node without its record still reads");
    assert_eq!(read.origin, OriginKind::Connector);
    assert!(read.sources.records.is_empty());
    assert_eq!(read.sources.value_from, None);
    assert!(read.sources.person_mark);
}

#[test]
fn a_removal_stores_no_node() {
    let plan = connector_plan(vec![remove_entity("project")]);

    assert!(
        fact_node(
            &plan,
            &plan.steps[0],
            now(),
            crate::domain::profile::profile_schema(),
            &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
            None
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn a_step_of_no_known_category_is_a_defect() {
    let plan = connector_plan(vec![add_value("hobby", "chess", json!("yes"))]);

    let message = internal(fact_node(
        &plan,
        &plan.steps[0],
        now(),
        crate::domain::profile::profile_schema(),
        &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
        None,
    ));

    assert!(message.contains("hobby"), "{message}");
}

#[test]
fn a_fact_must_hold_exactly_one_property() {
    let two = connector_plan(vec![add_entity("project", &[("a", "1"), ("b", "2")])]);
    let none = connector_plan(vec![Step {
        entity_kind: "project".to_owned(),
        change: Change::AddEntity {
            key: NodeKey("k".to_owned()),
            owner: None,
            properties: Vec::new(),
        },
        confidence: Some(0.9),
    }]);

    for plan in [two, none] {
        internal(fact_node(
            &plan,
            &plan.steps[0],
            now(),
            crate::domain::profile::profile_schema(),
            &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
            None,
        ));
    }
}

#[test]
fn a_fact_property_named_as_the_envelope_is_a_defect() {
    for name in ["origin", "record"] {
        let plan = connector_plan(vec![add_value("project", name, skills())]);

        let message = internal(fact_node(
            &plan,
            &plan.steps[0],
            now(),
            crate::domain::profile::profile_schema(),
            &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
            None,
        ));

        assert!(message.contains(name), "{message}");
    }
}

#[test]
fn a_property_change_is_refused_without_its_value_in_the_message() {
    let entity = NodeKey("construct:t:fact".to_owned());
    let secret = Property::new("project", json!("a secret value"));
    for (change, kind) in [
        (
            Change::AddProperty {
                entity: entity.clone(),
                property: secret.clone(),
            },
            "add-property",
        ),
        (
            Change::ReplaceProperty {
                entity: entity.clone(),
                property: secret,
            },
            "replace-property",
        ),
        (
            Change::RemoveProperty {
                entity,
                name: "project".to_owned(),
            },
            "remove-property",
        ),
    ] {
        let mut plan = connector_plan(vec![replace_property(
            "project",
            "project",
            "a secret value",
        )]);
        plan.steps[0].change = change;

        let message = internal(fact_node(
            &plan,
            &plan.steps[0],
            now(),
            crate::domain::profile::profile_schema(),
            &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
            None,
        ));

        assert!(message.contains(kind), "{message}");
        assert!(
            !message.contains("a secret value"),
            "no fact value: {message}"
        );
    }
}

/// A stored node of `type_id` holding `payload`.
pub(super) fn view(type_id: &str, payload: Option<Value>) -> NodeView {
    let subject = Subject {
        subject_id: Uuid::new_v4(),
        subject_type: None,
    };
    NodeView {
        node_key: "construct:t:fact".to_owned(),
        type_id: type_id.to_owned(),
        name: None,
        payload,
        has_embedding: false,
        labels: Vec::new(),
        adjacency: Vec::new(),
        adjacency_truncated: false,
        envelope: ElementEnvelope {
            tenant_id: Uuid::new_v4(),
            key: "construct:t:fact".to_owned(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            created_by: subject.clone(),
            updated_at: OffsetDateTime::UNIX_EPOCH,
            updated_by: subject,
            deleted_at: None,
            deleted_by: None,
            graph_revision: GraphRevision {
                source_epoch: 1,
                revision: 1,
            },
            version: None,
        },
    }
}

#[test]
fn a_stored_fact_reads_back_as_its_property_and_value() {
    let fact = fact_of(
        crate::domain::profile::profile_schema(),
        &view(
            &project_type(),
            Some(json!({ "project": skills(), "origin": {}, "record": {} })),
        ),
    )
    .expect("a fact");

    assert_eq!(fact.category, Category::PROJECT);
    assert_eq!(fact.property, "project");
    assert_eq!(fact.value, skills());
    assert_eq!(fact.node_key.0, "construct:t:fact");
}

#[test]
fn a_fact_node_that_holds_no_single_fact_is_a_defect_named_by_its_key() {
    for (type_id, payload, what) in [
        (&project_type(), None, "has no payload"),
        (
            &project_type(),
            Some(json!({ "origin": {}, "record": {} })),
            "exactly one fact property",
        ),
        (
            &project_type(),
            Some(json!({ "project": skills(), "other": "a secret value", "origin": {} })),
            "exactly one fact property",
        ),
        (
            &PROFILE_ROOT_TYPE.to_owned(),
            Some(json!({ "removals": [] })),
            "no node kind",
        ),
    ] {
        match fact_of(
            crate::domain::profile::profile_schema(),
            &view(type_id, payload),
        ) {
            Err(DomainError::Internal(message)) => {
                assert!(message.contains("construct:t:fact"), "{message}");
                assert!(message.contains(what), "{message}");
                assert!(!message.contains("a secret value"), "{message}");
            }
            other => panic!("{what}: {other:?}"),
        }
    }
}

#[test]
fn a_records_time_is_stored_in_utc() {
    let mut plan = connector_plan(vec![add_value("project", "project", skills())]);
    let Origin::Connector { observed_at, .. } = &mut plan.origin else {
        panic!("a record's plan");
    };
    *observed_at = OffsetDateTime::parse("2026-10-20T14:00:00+02:00", &Rfc3339).unwrap();

    let payload = node_of(&plan).payload.unwrap();

    assert_eq!(payload["origin"]["produced_at"], "2026-10-20T12:00:00Z");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Any confidence a model gives is stored as a number that reads back as
    /// the same `f32`.
    #[test]
    fn a_confidence_reads_back_as_the_value_given(given in 0.0_f32..=1.0) {
        let mut plan = connector_plan(vec![add_value("project", "project", skills())]);
        plan.steps[0].confidence = Some(given);

        let payload = node_of(&plan).payload.unwrap();

        let stored = payload["origin"]["confidence"].as_f64().expect("a number");
        #[expect(clippy::cast_possible_truncation, reason = "the value was an f32")]
        let back = stored as f32;
        prop_assert_eq!(back.to_bits(), given.to_bits(), "{} came back as {}", given, back);
    }

    /// Whatever fact a step stores, from whatever source, reads back as the
    /// same category, property and value.
    #[test]
    fn a_stored_fact_reads_back_as_written(
        category in prop::sample::select(Category::all(crate::domain::profile::profile_schema())),
        property in "[a-z_]{1,16}".prop_filter("no envelope member", |name| {
            name != "origin" && name != "record"
        }),
        value in ".*",
        source in 0_usize..4,
    ) {
        let step = add_value(category.name(), &property, json!(value));
        let plan = connector_plan(vec![step]);
        let someone = Uuid::new_v4();
        let plan = match source {
            0 => plan,
            1 => {
                let mut plan = plan;
                plan.origin = Origin::Agent { agent: someone };
                plan
            }
            2 => by_a_person(plan, Origin::Reviewer { reviewer: someone }),
            _ => by_a_person(plan, Origin::Administrator { administrator: someone }),
        };
        let node = node_of(&plan);

        let fact = fact_of(crate::domain::profile::profile_schema(), &view(&node.type_id, node.payload)).expect("a fact");

        prop_assert_eq!(fact.category, category);
        prop_assert_eq!(fact.property, property);
        prop_assert_eq!(fact.value, json!(value));
    }
}

#[test]
fn a_stored_node_that_breaks_the_fact_shape_is_reported_with_its_key() {
    let skill = |payload: Value| view(&project_type(), Some(payload));
    for (what, node) in [
        (
            "of no person type",
            view(PROFILE_ROOT_TYPE, Some(json!({}))),
        ),
        ("without a payload", view(&project_type(), None)),
        (
            "with a payload that is no object",
            skill(json!(["project"])),
        ),
        (
            "without a fact property",
            skill(json!({ "origin": { "method": "admin.edit" } })),
        ),
        (
            "with two fact properties",
            skill(
                json!({ "project": skills(), "name": "x", "origin": { "method": "admin.edit" } }),
            ),
        ),
        (
            "with an origin of no known source",
            skill(json!({ "project": skills(), "origin": { "method": "somewhere.else" } })),
        ),
    ] {
        let result = stored_fact_of(crate::domain::profile::profile_schema(), &node);

        let Err(DomainError::Internal(message)) = result else {
            panic!("{what}: an internal error, got {result:?}");
        };
        assert!(message.contains(&node.node_key), "{what}: {message}");
        assert!(!message.contains("Rust"), "{what}: no value in {message}");
    }
}

#[tracing_test::traced_test]
#[test]
fn a_produced_at_that_does_not_parse_is_served_as_absent_and_logged() {
    let node = view(
        &project_type(),
        Some(json!({
            "project": skills(),
            "origin": { "method": "admin.edit", "produced_at": "yesterday" },
        })),
    );

    let fact = stored_fact_of(crate::domain::profile::profile_schema(), &node)
        .expect("the fact is still served");

    assert_eq!(fact.origin, OriginKind::Administrator);
    assert_eq!(fact.produced_at, None);
    assert!(logs_contain("not RFC 3339"));
    assert!(logs_contain("error="), "the parse error is logged");
    assert!(logs_contain(&node.node_key));
}

#[tracing_test::traced_test]
#[test]
fn a_produced_at_that_is_not_a_string_is_served_as_absent_and_logged() {
    let node = view(
        &project_type(),
        Some(json!({
            "project": skills(),
            "origin": { "method": "admin.edit", "produced_at": 1_700_000_000 },
        })),
    );

    let fact = stored_fact_of(crate::domain::profile::profile_schema(), &node)
        .expect("the fact is still served");

    assert_eq!(fact.produced_at, None);
    assert!(logs_contain("not a string"));
}

use serde_json::json;

use super::candidates::{gate, signal};
use super::test_data::{SUBJECT, TENANT, catalog, origin};
use crate::domain::plan::{Change, Forgetting, NodeKey, Plan, Property, Step};
use crate::domain::profile::Candidate;

fn adding(kind: &str, key: &NodeKey, owner: Option<&NodeKey>, value: serde_json::Value) -> Step {
    Step {
        entity_kind: kind.to_owned(),
        change: Change::AddEntity {
            key: key.clone(),
            owner: owner.cloned(),
            properties: vec![Property::new(kind, value)],
        },
        confidence: Some(0.7),
    }
}

fn plan(steps: Vec<Step>) -> Plan {
    Plan {
        tenant_id: TENANT,
        subject_id: SUBJECT,
        origin: origin(),
        restated: Vec::new(),
        forgetting: Forgetting::default(),
        profile_version: Some(7),
        steps,
        candidates: None,
    }
}

fn held_project(signals: &[&str]) -> Candidate {
    Candidate {
        kind: "project".to_owned(),
        key: "orion".to_owned(),
        value: json!({ "name": "Orion" }),
        owner: None,
        signals: signals.iter().map(|said| (*said).to_owned()).collect(),
    }
}

#[test]
fn every_kind_is_held_not_just_one() {
    let key = NodeKey::new_in(TENANT);
    let team = NodeKey::new_in(TENANT);
    let mut plan = plan(vec![
        adding("project", &key, None, json!({ "name": "Orion" })),
        adding("team", &team, None, json!({ "name": "Platform" })),
    ]);

    gate(&catalog(), &mut plan, &[], &signal("agent", "one"), 2);

    assert!(plan.steps.is_empty());
    let held = plan.candidates.expect("held");
    let kinds: Vec<&str> = held.iter().map(|held| held.kind.as_str()).collect();
    assert_eq!(kinds, ["project", "team"]);
}

#[test]
fn what_a_held_entity_would_link_or_own_is_not_stored_either() {
    let project = NodeKey::new_in(TENANT);
    let commitment = NodeKey::new_in(TENANT);
    let mut plan = plan(vec![
        adding("project", &project, None, json!({ "name": "Orion" })),
        adding(
            "commitment",
            &commitment,
            Some(&project),
            json!({ "kind": "action", "text": "ship it" }),
        ),
    ]);

    gate(&catalog(), &mut plan, &[], &signal("agent", "one"), 2);

    assert!(plan.steps.is_empty(), "{:?}", plan.steps);
    assert_eq!(plan.candidates.expect("held").len(), 1);
}

#[test]
fn the_same_message_is_one_signal() {
    let key = NodeKey::new_in(TENANT);
    let said = signal("agent", "Orion is new");
    let held = [held_project(&[said.as_str()])];
    let mut plan = plan(vec![adding(
        "project",
        &key,
        None,
        json!({ "name": "orion" }),
    )]);

    gate(&catalog(), &mut plan, &held, &said, 2);

    assert!(plan.steps.is_empty());
    assert_eq!(plan.candidates, None, "nothing changed");
}

#[test]
fn a_second_message_promotes_and_the_candidate_is_gone() {
    let key = NodeKey::new_in(TENANT);
    let held = [held_project(&[signal("agent", "one").as_str()])];
    let mut plan = plan(vec![adding(
        "project",
        &key,
        None,
        json!({ "name": "Orion" }),
    )]);

    gate(&catalog(), &mut plan, &held, &signal("agent", "two"), 2);

    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.candidates, Some(Vec::new()));
}

#[test]
fn a_step_the_planner_is_sure_of_is_stored_at_once_and_a_weaker_one_waits() {
    let sure = NodeKey::new_in(TENANT);
    let unsure = NodeKey::new_in(TENANT);
    let mut sure_step = adding("project", &sure, None, json!({ "name": "Orion" }));
    sure_step.confidence = Some(0.9);
    let mut unsure_step = adding("team", &unsure, None, json!({ "name": "Platform" }));
    unsure_step.confidence = Some(0.89);
    let mut plan = plan(vec![sure_step, unsure_step]);

    gate(&catalog(), &mut plan, &[], &signal("agent", "one"), 2);

    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].entity_kind, "project");
    let held = plan.candidates.expect("the weaker one is held");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, "team");
}

#[test]
fn a_sure_step_takes_a_held_candidate_with_it() {
    let key = NodeKey::new_in(TENANT);
    let mut step = adding("project", &key, None, json!({ "name": "Orion" }));
    step.confidence = Some(0.95);
    let mut plan = plan(vec![step]);

    gate(
        &catalog(),
        &mut plan,
        &[held_project(&["agent/earlier"])],
        &signal("agent", "now"),
        3,
    );

    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.candidates, Some(Vec::new()));
}

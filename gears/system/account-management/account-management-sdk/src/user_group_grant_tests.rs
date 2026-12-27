#![allow(clippy::expect_used, reason = "test assertions")]

use gts::GtsSchema;
use serde_json::{Value, json};
use toolkit::gts::PluginV1;
use toolkit_gts::gts_id;

use super::{AssignmentPolicy, UserGroupGrantGuardError, UserGroupGrantGuardUnavailable};
use crate::UserGroupGrantGuardSpecV1;

const SPEC: &str = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.am.user_group_grant_guard.v1~");

/// The document that a grant authority publishes.
fn instance(assignment_policy: AssignmentPolicy) -> Value {
    let guard = PluginV1::<UserGroupGrantGuardSpecV1> {
        id: UserGroupGrantGuardSpecV1::gts_make_instance_id("test.pkg._.guard.v1"),
        vendor: "test".to_owned(),
        priority: 0,
        properties: UserGroupGrantGuardSpecV1 { assignment_policy },
    };
    serde_json::to_value(&guard).expect("JSON")
}

fn read(document: Value) -> Result<AssignmentPolicy, String> {
    serde_json::from_value::<PluginV1<UserGroupGrantGuardSpecV1>>(document)
        .map(|guard| guard.properties.assignment_policy)
        .map_err(|err| err.to_string())
}

#[test]
fn an_instance_id_names_the_guard_type_and_the_authority() {
    assert_eq!(UserGroupGrantGuardSpecV1::TYPE_ID, SPEC);
    assert_eq!(
        instance(AssignmentPolicy::RosterIndependent)["id"],
        json!(format!("{SPEC}test.pkg._.guard.v1"))
    );
}

#[test]
fn both_policies_survive_the_published_document() {
    for (policy, wire) in [
        (AssignmentPolicy::RosterIndependent, "roster_independent"),
        (AssignmentPolicy::RosterDependent, "roster_dependent"),
    ] {
        let document = instance(policy);
        assert_eq!(document["properties"], json!({"assignment_policy": wire}));
        assert_eq!(read(document), Ok(policy));
    }
}

/// A missing policy must never turn into one that AM accepts.
#[test]
fn a_document_without_a_known_policy_cannot_be_read() {
    let mut missing = instance(AssignmentPolicy::RosterIndependent);
    missing["properties"] = json!({});
    let err = read(missing).expect_err("no policy");
    assert!(err.contains("assignment_policy"), "{err}");

    let mut unknown = instance(AssignmentPolicy::RosterIndependent);
    unknown["properties"]["assignment_policy"] = json!("sometimes");
    let err = read(unknown).expect_err("no such policy");
    assert!(err.contains("sometimes"), "{err}");
}

/// The types registry refuses such a document before AM reads it.
#[test]
fn the_published_type_requires_the_policy() {
    let schema = UserGroupGrantGuardSpecV1::gts_schema_with_refs();
    let schema = schema.to_string();
    assert!(
        schema.contains(r#""required":["assignment_policy"]"#),
        "{schema}"
    );
    let published = crate::gts_declarations()
        .into_iter()
        .any(|(id, _)| id == SPEC);
    assert!(published, "AM publishes the type with the SDK declarations");
}

#[test]
fn an_error_says_what_happened() {
    let refused = UserGroupGrantGuardError::Refused {
        reason: "ROLE_NOT_ASSIGNABLE".to_owned(),
        detail: "role owner".to_owned(),
    };
    assert_eq!(
        refused.to_string(),
        "refused (ROLE_NOT_ASSIGNABLE): role owner"
    );
    let unavailable = UserGroupGrantGuardError::Unavailable {
        detail: "no database".to_owned(),
    };
    assert_eq!(unavailable.to_string(), "unavailable: no database");
    let unavailable = UserGroupGrantGuardUnavailable {
        detail: "no database".to_owned(),
    };
    assert_eq!(unavailable.to_string(), "unavailable: no database");
}

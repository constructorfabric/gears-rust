//! The RG base type is a crate-local declaration for group and membership schemas.

#![allow(clippy::expect_used, reason = "test assertions")]

use gts::GtsSchema;
use serde_json::json;
use toolkit_gts::gts_id;

use super::{
    GROUP_MEMBERSHIP_TYPE_ID, ResourceGroupMembershipV1, ResourceGroupTypeV2, TENANT_GROUP_TYPE_ID,
};

const BASE: &str = gts_id!("cf.core.rg.group.v2~");

#[test]
fn default_tenant_uses_the_rg_namespace() {
    assert_eq!(
        TENANT_GROUP_TYPE_ID,
        gts_id!("cf.core.rg.group.v2~cf.core.rg.tenant.v1~")
    );
}

#[test]
fn the_base_types_and_guard_spec_are_this_crates_declarations() {
    let ids: Vec<String> = crate::gts_declarations()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        ids,
        [
            BASE,
            gts_id!("cf.core.rg.group_membership.v1~"),
            gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.rg.membership_guard.v1~"),
        ]
    );
}

#[test]
fn a_membership_guard_instance_builds_under_the_spec_type() {
    let (id, payload) = toolkit_gts::PluginV1::<crate::MembershipGuardSpecV1>::build_registration(
        "test.pkg._.guard.v1",
        "test",
        0,
    )
    .expect("build_registration");
    assert!(
        id.as_ref().starts_with(gts_id!(
            "cf.toolkit.plugins.plugin.v1~cf.core.rg.membership_guard.v1~"
        )),
        "{id}"
    );
    assert_eq!(payload["id"], id.as_ref());
}

#[test]
fn the_group_envelope_carries_an_optional_metadata_object() {
    let schema = ResourceGroupTypeV2::<()>::gts_schema_with_refs();
    let traits = &schema["x-gts-traits-schema"];
    assert_eq!(traits["required"], json!(["membership_type"]));
    // Closed: derived types narrow these traits but cannot declare their own,
    // so a later optional trait is an additive change to the base.
    assert_eq!(traits["additionalProperties"], json!(false), "{traits}");
    // Optional, defaulting to blocking: a type that predates the trait, or says
    // nothing, keeps its tenant from being deleted.
    assert_eq!(
        traits["properties"]["blocks_tenant_deletion"]["type"],
        "boolean"
    );
    assert_eq!(
        traits["properties"]["blocks_tenant_deletion"]["default"], true,
        "{traits}"
    );
    assert_eq!(
        traits["properties"]["membership_type"]["x-gts-type-ref"],
        GROUP_MEMBERSHIP_TYPE_ID
    );
    assert!(schema["properties"].get("membership_type").is_none());
    assert!(schema.get("x-gts-traits").is_none());
    assert_eq!(schema["properties"]["metadata"]["type"], "object");
    assert_eq!(schema["required"], json!(["parent_type"]));
}

#[test]
fn the_membership_base_requires_an_any_type_resource_type() {
    let schema = ResourceGroupMembershipV1::gts_schema_with_refs();
    assert_eq!(schema["x-gts-abstract"], true, "{schema}");
    assert_eq!(
        schema["required"],
        json!(["resource_type"]),
        "only the member type is part of a membership payload"
    );
    let resource_type = &schema["properties"]["resource_type"];
    assert_eq!(resource_type["type"], "string");
    assert_eq!(resource_type["x-gts-type-ref"], "gts.*");
}

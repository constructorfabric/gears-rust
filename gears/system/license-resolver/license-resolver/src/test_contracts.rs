//! Licensing contracts standing in for a consuming Gear's published surface.
//!
//! Declared with the real `#[gts_type_schema]` macro rather than hand-written
//! JSON, so tests run against the schema shape a Gear actually registers. These
//! are external GTS types, not domain models, which is why they live outside the
//! domain layer.

use gts::{GtsId, GtsRefValidation, GtsSchema, GtsStore, GtsTypeId};
use license_resolver_sdk::gts::{LicenseResourceV1, LicenseSubjectV1};
use serde_json::Value;
use toolkit_gts::gts_id;
use types_registry_sdk::{LifecycleStatus, Ownership, TypeSchema};

/// Subject contract: `metadata: { category: string }`.
#[toolkit_gts::gts_type_schema(
    dir_path = "schemas",
    base = LicenseSubjectV1,
    type_id = gts_id!("cf.core.lic.subj.v1~test.lic.gateway.user.v1~"),
    description = "test Subject licensing contract",
    properties = "category"
)]
#[derive(Default)]
pub struct TestUserSubjectV1 {
    category: String,
}

/// Subject contract without metadata, the target of principal mappings.
#[toolkit_gts::gts_type_schema(
    dir_path = "schemas",
    base = LicenseSubjectV1,
    type_id = gts_id!("cf.core.lic.subj.v1~test.lic.gateway.seat.v1~"),
    description = "test Subject licensing contract without metadata",
    properties = ""
)]
#[derive(Default)]
pub struct TestSeatSubjectV1;

/// Resource contract admitting [`TestUserSubjectV1`] and [`TestSeatSubjectV1`].
#[toolkit_gts::gts_type_schema(
    dir_path = "schemas",
    base = LicenseResourceV1,
    type_id = gts_id!("cf.core.lic.res.v1~test.lic.gateway.model_usage.v1~"),
    description = "test Resource licensing contract",
    properties = "model_vendor,model_name",
    traits = serde_json::json!({
        "admitted_subjects": [
            gts_id!("cf.core.lic.subj.v1~test.lic.gateway.user.v1~"),
            gts_id!("cf.core.lic.subj.v1~test.lic.gateway.seat.v1~"),
        ]
    })
)]
#[derive(Default)]
pub struct TestModelUsageResourceV1 {
    model_vendor: String,
    model_name: String,
}

/// A second Subject contract, deliberately *not* admitted by
/// [`TestModelUsageResourceV1`].
#[toolkit_gts::gts_type_schema(
    dir_path = "schemas",
    base = LicenseSubjectV1,
    type_id = gts_id!("cf.core.lic.subj.v1~test.lic.gateway.tenant.v1~"),
    description = "test Subject licensing contract that no test Resource admits",
    properties = "tier"
)]
#[derive(Default)]
pub struct TestTenantSubjectV1 {
    tier: String,
}

/// Resource contract that declares no `traits` at all, so trait resolution falls
/// back to the abstract base's `admitted_subjects: []`.
#[toolkit_gts::gts_type_schema(
    dir_path = "schemas",
    base = LicenseResourceV1,
    type_id = gts_id!("cf.core.lic.res.v1~test.lic.gateway.bare.v1~"),
    description = "test Resource contract declaring no admitted subjects",
    properties = "model_name"
)]
#[derive(Default)]
pub struct TestBareResourceV1 {
    model_name: String,
}

pub const SUBJECT_BASE: &str = <LicenseSubjectV1<()> as GtsSchema>::TYPE_ID;
pub const RESOURCE_BASE: &str = <LicenseResourceV1<()> as GtsSchema>::TYPE_ID;
pub const USER_SUBJECT: &str = <TestUserSubjectV1 as GtsSchema>::TYPE_ID;
pub const TENANT_SUBJECT: &str = <TestTenantSubjectV1 as GtsSchema>::TYPE_ID;
pub const SEAT_SUBJECT: &str = <TestSeatSubjectV1 as GtsSchema>::TYPE_ID;
pub const MODEL_USAGE_RESOURCE: &str = <TestModelUsageResourceV1 as GtsSchema>::TYPE_ID;
pub const BARE_RESOURCE: &str = <TestBareResourceV1 as GtsSchema>::TYPE_ID;

/// `body` as the registry serves it: resolved over its `ancestors`, base first,
/// by the GTS library the registry itself resolves with.
///
/// A contract the library refuses cannot be admitted either, so it has no
/// snapshot: a test of catalog drift edits the snapshot of a sound contract.
///
/// # Panics
/// If the library refuses the contract or an ancestor.
#[must_use]
pub fn admitted(type_id: &str, body: Value, ancestors: &[&TypeSchema]) -> TypeSchema {
    let mut store = GtsStore::new();
    for ancestor in ancestors {
        let content = ancestor.content.as_ref().expect("a fixture has content");
        store
            .register_schema(ancestor.type_id.as_ref(), content)
            .expect("an ancestor registers");
    }
    store
        .register_schema(type_id, &body)
        .expect("a test contract registers");
    let resolved = store
        .validate_schema_with(type_id, GtsRefValidation::None)
        .unwrap_or_else(|error| panic!("{type_id} resolves: {error}"));
    TypeSchema {
        type_id: GtsTypeId::new(type_id),
        type_uuid: GtsId::try_new(type_id)
            .expect("a test contract id is well formed")
            .to_uuid(),
        lifecycle_status: LifecycleStatus::Active,
        ownership: Ownership::Global,
        origin: None,
        content: Some(body),
        resolved_schema: Some(resolved.schema),
        effective_traits: Some(resolved.effective_traits),
        effective_traits_schema: Some(resolved.effective_traits_schema),
        provenance: None,
    }
}

/// A type declared with `#[gts_type_schema]`, over its `ancestors`.
fn declared<T: GtsSchema>(ancestors: &[&TypeSchema]) -> TypeSchema {
    admitted(T::TYPE_ID, T::gts_schema_with_refs(), ancestors)
}

/// The abstract Subject licensing base, exactly as the SDK publishes it.
#[must_use]
pub fn subject_base_schema() -> TypeSchema {
    declared::<LicenseSubjectV1<()>>(&[])
}

/// The abstract Resource licensing base, exactly as the SDK publishes it.
#[must_use]
pub fn resource_base_schema() -> TypeSchema {
    declared::<LicenseResourceV1<()>>(&[])
}

#[must_use]
pub fn user_subject_schema() -> TypeSchema {
    declared::<TestUserSubjectV1>(&[&subject_base_schema()])
}

/// A Subject contract derived from [`TestUserSubjectV1`], with the same shape.
pub const ADMIN_SUBJECT: &str =
    gts_id!("cf.core.lic.subj.v1~test.lic.gateway.user.v1~test.lic.gateway.admin.v1~");

#[must_use]
pub fn admin_subject_schema() -> TypeSchema {
    let mut body = TestUserSubjectV1::gts_schema_with_refs();
    body["$id"] = Value::String(format!("gts://{ADMIN_SUBJECT}"));
    body["allOf"] = serde_json::json!([{ "$ref": format!("gts://{USER_SUBJECT}") }]);
    admitted(
        ADMIN_SUBJECT,
        body,
        &[&subject_base_schema(), &user_subject_schema()],
    )
}

#[must_use]
pub fn tenant_subject_schema() -> TypeSchema {
    declared::<TestTenantSubjectV1>(&[&subject_base_schema()])
}

#[must_use]
pub fn model_usage_schema() -> TypeSchema {
    declared::<TestModelUsageResourceV1>(&[&resource_base_schema()])
}

#[must_use]
pub fn bare_resource_schema() -> TypeSchema {
    declared::<TestBareResourceV1>(&[&resource_base_schema()])
}

#[must_use]
pub fn seat_subject_schema() -> TypeSchema {
    declared::<TestSeatSubjectV1>(&[&subject_base_schema()])
}

/// Principal types: a base, a user type under it, an operator subtype of user.
pub const PRINCIPAL_BASE: &str = gts_id!("cf.core.identity.principal.v1~");
pub const USER_PRINCIPAL: &str = gts_id!("cf.core.identity.principal.v1~cf.core.identity.user.v1~");
pub const OPERATOR_PRINCIPAL: &str =
    gts_id!("cf.core.identity.principal.v1~cf.core.identity.user.v1~test.op.identity.myuser.v1~");

fn principal_schema(type_id: &str, ancestors: &[&TypeSchema]) -> TypeSchema {
    let mut body = serde_json::json!({
        "$id": format!("gts://{type_id}"),
        "$schema": gts::JSON_SCHEMA_DRAFT_07,
        "type": "object",
    });
    if let Some(parent) = ancestors.last() {
        body["allOf"] =
            serde_json::json!([{ "$ref": format!("gts://{}", parent.type_id.as_ref()) }]);
    }
    admitted(type_id, body, ancestors)
}

/// The principal-type chains as the registry resolves them.
#[must_use]
pub fn principal_schemas() -> [TypeSchema; 3] {
    let base = principal_schema(PRINCIPAL_BASE, &[]);
    let user = principal_schema(USER_PRINCIPAL, &[&base]);
    let operator = principal_schema(OPERATOR_PRINCIPAL, &[&base, &user]);
    [base, user, operator]
}

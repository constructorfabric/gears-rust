//! Tests for the types registry as the source of value types, over the SDK's
//! own double of both contracts.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use toolkit_canonical_errors::CanonicalError;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry, Seed};
use uuid::Uuid;

use super::RegistryTypes;
use crate::domain::declaration::TypeTraits as _;
use crate::domain::error::DomainError;
use crate::domain::validation::{TypeReader, TypeValidator as _};
use crate::field;
use crate::infra::type_validator::{GtsTypeValidator, SchemaSource as _};
use crate::test_support::{context_for, hub_over};

const BASE: &str = "gts.acme.demo.values.limit.v1~";
const DERIVED: &str = "gts.acme.demo.values.limit.v1~acme.demo.values.retry_limit.v1~";
const REGION: &str = "gts.acme.demo.values.region.v1~";
const REGION_OF: &str = "gts.acme.demo.values.region_name.v1~";

fn document(id: &str, body: Value) -> Value {
    let mut document = json!({
        "$id": format!("gts://{id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
    });
    let (Some(fields), Value::Object(body)) = (document.as_object_mut(), body) else {
        unreachable!("both are objects")
    };
    fields.extend(body);
    document
}

/// A type with a trait, a type derived from it, and an enumeration of regions
/// with a type drawing from it.
fn registry() -> Arc<MockTypesRegistry> {
    let registry = Arc::new(MockTypesRegistry::new());
    registry.seed(
        BASE,
        document(
            BASE,
            json!({
                "type": "integer",
                "x-gts-traits-schema": {
                    "type": "object",
                    "properties": { "secret": { "type": "boolean" } }
                },
                "x-gts-traits": { "secret": true }
            }),
        ),
    );
    registry.seed(
        DERIVED,
        document(
            DERIVED,
            json!({ "allOf": [{ "$ref": format!("gts://{BASE}") }], "minimum": 1 }),
        ),
    );
    registry.seed(REGION, document(REGION, json!({ "type": "object" })));
    registry.seed(
        &format!("{REGION}acme.demo.regions.north.v1"),
        json!({ "id": format!("{REGION}acme.demo.regions.north.v1") }),
    );
    registry.seed(
        REGION_OF,
        document(
            REGION_OF,
            json!({
                "type": "string",
                "x-gts-traits-schema": {
                    "type": "object",
                    "properties": { "dynamic_enum_source": { "type": "string" } }
                },
                "x-gts-traits": { "dynamic_enum_source": REGION }
            }),
        ),
    );
    registry
}

fn types(registry: &Arc<MockTypesRegistry>) -> RegistryTypes {
    RegistryTypes::new(hub_over(registry))
}

fn refused(error: DomainError) -> CanonicalError {
    CanonicalError::from(error)
}

#[tokio::test]
async fn a_type_is_read_with_its_whole_chain_in_one_batch() {
    let registry = registry();
    let found = types(&registry)
        .type_schema(TypeReader::Service, DERIVED)
        .await
        .expect("read")
        .expect("registered");
    let ids: Vec<&Value> = found.authored.iter().map(|level| &level["$id"]).collect();
    assert_eq!(
        ids,
        [
            &json!(format!("gts://{DERIVED}")),
            &json!(format!("gts://{BASE}"))
        ],
        "the type first, then what it derives from"
    );
    assert_eq!(found.effective_traits, json!({ "secret": true }));
    assert!(!found.tenant_owned);
    assert_eq!(registry.calls(Call::BatchGet), 1);
}

#[tokio::test]
async fn a_deleted_or_absent_type_is_no_type_and_a_deleted_member_is_no_member() {
    let registry = registry();
    let member = format!("{REGION}acme.demo.regions.south.v1");
    registry.seed_entity(Seed::new(&member, json!({ "id": member })).deleted());
    registry.seed_entity(Seed::new(BASE, document(BASE, json!({ "type": "integer" }))).deleted());
    let types = types(&registry);
    for id in [BASE, "gts.acme.demo.values.nowhere.v1~"] {
        assert!(
            types
                .type_schema(TypeReader::Service, id)
                .await
                .expect("read")
                .is_none(),
            "{id}"
        );
    }
    let north = format!("{REGION}acme.demo.regions.north.v1");
    let members = types
        .resolve_instances(TypeReader::Service, &[&north, &member, "no id"])
        .await
        .expect("read");
    assert_eq!(members.len(), 1);
    assert_eq!(members[&north], REGION);
    let traits = types
        .effective_traits(TypeReader::Service, &[BASE.to_owned(), "no id".to_owned()])
        .await
        .expect("read");
    assert_eq!(traits[BASE], None);
    assert_eq!(traits["no id"], None);
}

#[tokio::test]
async fn a_callers_reads_and_what_its_value_refers_to_are_made_as_the_caller() {
    // The type, its enumeration source and the members a value names: all
    // three go to the tenant contract under the context the request came with,
    // and none is read under the service's own identity.
    let registry = registry();
    let caller = context_for(Uuid::from_u128(0xa));
    let validator = GtsTypeValidator::new(types(&registry));
    let accepted = validator
        .validate_value(
            TypeReader::Caller(&caller),
            REGION_OF,
            &json!(format!("{REGION}acme.demo.regions.north.v1")),
        )
        .await
        .expect("judged");
    assert!(accepted.is_accepted(), "{accepted:?}");
    let seen = registry.caller_contexts(Call::BatchGet);
    assert_eq!(seen.len(), 3);
    assert!(
        seen.iter()
            .all(|ctx| ctx.subject_id() == caller.subject_id()
                && ctx.subject_tenant_id() == caller.subject_tenant_id())
    );
    assert_eq!(registry.platform_calls(Call::BatchGet), 0);

    validator
        .validate_value(TypeReader::Service, BASE, &json!(3))
        .await
        .expect("judged");
    assert_eq!(registry.platform_calls(Call::BatchGet), 1);
    assert_eq!(registry.caller_contexts(Call::BatchGet).len(), 3);
}

#[tokio::test]
async fn a_refusal_of_the_caller_is_told_as_one_and_any_other_failure_is_an_outage() {
    let caller = context_for(Uuid::from_u128(0xa));
    let unauthenticated = || {
        refused(DomainError::Unauthenticated {
            dependency: "types registry",
        })
    };
    let denied = || refused(DomainError::Unauthorized { resource: "type" });
    let down = || CanonicalError::service_unavailable().create();
    let refused_for = |reason: &str| {
        CanonicalError::unauthenticated()
            .with_reason(reason)
            .create()
    };
    for (error, reader, expected) in [
        // A registry that can authenticate nobody says nothing of this caller,
        // whose session is as good as any; one that names the credential does.
        (
            refused_for("TENANT_AUTH_NOT_CONFIGURED"),
            TypeReader::Caller(&caller),
            "503",
        ),
        (
            refused_for("TENANT_AUTHENTICATION_UNAVAILABLE"),
            TypeReader::Caller(&caller),
            "503",
        ),
        (
            refused_for("MISSING_BEARER"),
            TypeReader::Caller(&caller),
            "401",
        ),
        (unauthenticated(), TypeReader::Caller(&caller), "401"),
        (denied(), TypeReader::Caller(&caller), "403"),
        (down(), TypeReader::Caller(&caller), "503"),
        // Refusing the service itself is a fault of the deployment, which a
        // caller has no part in.
        (unauthenticated(), TypeReader::Service, "503"),
        (denied(), TypeReader::Service, "503"),
        (down(), TypeReader::Service, "503"),
    ] {
        let registry = registry();
        registry.inject(Fault::on(Call::BatchGet).fail(error));
        let types = types(&registry);
        let failures = [
            types.type_schema(reader, BASE).await.map(|_| ()),
            types
                .resolve_instances(reader, &[&format!("{REGION}acme.demo.regions.north.v1")])
                .await
                .map(|_| ()),
            types
                .effective_traits(reader, &[BASE.to_owned()])
                .await
                .map(|_| ()),
        ];
        for failure in failures {
            let status = match &failure {
                Err(DomainError::Unauthenticated { .. }) => "401",
                Err(DomainError::Unauthorized { .. }) => "403",
                Err(DomainError::Unavailable { .. }) => "503",
                other => panic!("expected {expected}, got {other:?}"),
            };
            assert_eq!(status, expected);
        }
    }
}

#[tokio::test]
async fn a_read_the_registry_refuses_as_malformed_is_this_services_fault_with_the_reason_kept() {
    // The ids are checked before the call, so the argument at fault is this
    // service's; it must not read as a type nobody registered.
    let registry = registry();
    registry.inject(
        Fault::on(Call::BatchGet).fail(refused(DomainError::Validation {
            field: "items".to_owned(),
            code: field::ODATA_QUERY,
            message: "at most 100 items".to_owned(),
        })),
    );
    match types(&registry)
        .type_schema(TypeReader::Service, BASE)
        .await
    {
        Err(DomainError::Internal { diagnostic }) => {
            assert!(diagnostic.contains("at most 100 items"), "{diagnostic}");
        }
        other => panic!("expected the internal fault, got {:?}", other.map(|_| ())),
    }
}

#[tokio::test(start_paused = true)]
async fn a_registry_that_does_not_answer_is_an_outage_after_the_bound() {
    let registry = registry();
    registry.inject(Fault::on(Call::BatchGet).delay(Duration::from_secs(3600)));
    let started = tokio::time::Instant::now();
    let outcome = types(&registry)
        .with_timeout(Duration::from_secs(2))
        .type_schema(TypeReader::Service, BASE)
        .await;
    assert!(matches!(outcome, Err(DomainError::Unavailable { .. })));
    assert_eq!(started.elapsed(), Duration::from_secs(2));
}

#[tokio::test]
async fn a_registry_that_is_not_in_the_hub_is_an_outage_of_the_read() {
    let caller = context_for(Uuid::from_u128(0xa));
    let types = RegistryTypes::new(Arc::new(toolkit::client_hub::ClientHub::new()));
    for reader in [TypeReader::Service, TypeReader::Caller(&caller)] {
        assert!(matches!(
            types.type_schema(reader, BASE).await,
            Err(DomainError::Unavailable { .. })
        ));
    }
}

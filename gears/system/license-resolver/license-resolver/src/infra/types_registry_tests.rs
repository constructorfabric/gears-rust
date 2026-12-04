//! Unit tests for the classification of registry failures and the contract
//! the adapter reads.
//!
//! The three-way split is the whole point of the adapter: a caller's typo, an
//! unregistered contract, and an outage must not be reported as each other.

use gts::GtsSchema;
use toolkit_canonical_errors::CanonicalError;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry, Seed};

use super::*;
use crate::domain::test_support::{
    MODEL_USAGE_RESOURCE, RESOURCE_BASE, SUBJECT_BASE, TestModelUsageResourceV1, USER_SUBJECT,
    model_usage_schema, user_subject_schema,
};

/// A platform registry fake holding the licensing bases and the test contracts.
fn registry() -> Arc<MockTypesRegistry> {
    let registry = Arc::new(MockTypesRegistry::new());
    registry.seed_inventory();
    for schema in [user_subject_schema(), model_usage_schema()] {
        registry.seed(schema.type_id.as_ref(), schema.raw_schema);
    }
    registry
}

fn adapter(registry: &Arc<MockTypesRegistry>) -> GtsContractRegistry {
    let hub = Arc::new(ClientHub::default());
    registry.install(&hub);
    GtsContractRegistry::new(hub)
}

#[tokio::test]
async fn a_registered_contract_resolves_with_its_chain() {
    let contract = adapter(&registry())
        .contract_schema(RegistryCaller::Platform, MODEL_USAGE_RESOURCE)
        .await
        .expect("a registered contract resolves");

    assert_eq!(contract.type_id.as_ref(), MODEL_USAGE_RESOURCE);
    assert!(contract.type_id.as_ref().starts_with(RESOURCE_BASE));
    assert!(contract.content.is_some(), "own body is read");
    assert_eq!(
        contract.effective_traits.as_ref().expect("traits")["admitted_subjects"],
        <TestModelUsageResourceV1 as GtsSchema>::gts_schema_with_refs()["x-gts-traits"]["admitted_subjects"],
        "the traits are read off the resolved chain"
    );
    // The resolved schema is a usable validator for the contract object.
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .build(contract.resolved_schema.as_ref().expect("resolved schema"))
        .expect("the resolved schema compiles");
    assert!(!validator.is_valid(&serde_json::json!({ "type": 7 })));
}

#[tokio::test]
async fn a_licensing_base_is_abstract() {
    let contract = adapter(&registry())
        .contract_schema(RegistryCaller::Platform, SUBJECT_BASE)
        .await
        .expect("the base is published");
    assert_eq!(
        contract.content.as_ref().expect("content")["x-gts-abstract"],
        serde_json::json!(true)
    );
}

#[tokio::test]
async fn an_absent_or_deleted_contract_is_unregistered() {
    let registry = registry();
    registry.seed_entity(Seed::new(USER_SUBJECT, user_subject_schema().raw_schema).deleted());
    let adapter = adapter(&registry);

    for id in [USER_SUBJECT, "gts.cf.core.lic.subj.v1~acme.x.y.absent.v1~"] {
        let err = adapter
            .contract_schema(RegistryCaller::Platform, id)
            .await
            .expect_err("nothing usable is registered");
        assert!(
            matches!(err, ContractRegistryError::Unregistered),
            "{id}: expected Unregistered, got: {err:?}"
        );
    }
}

/// A malformed id is the caller's mistake. Folding it into the outage arm would
/// tell an operator the registry is down because a caller sent a typo.
#[tokio::test]
async fn a_malformed_type_id_is_the_callers_fault_not_an_outage() {
    let adapter = adapter(&registry());

    for bad in ["", "not-a-gts-id", "gts.cf.core.lic.subj.v1"] {
        let err = match adapter.contract_schema(RegistryCaller::Platform, bad).await {
            Err(err) => err,
            Ok(schema) => panic!("'{bad}' must not resolve, got {}", schema.type_id),
        };
        assert!(
            matches!(err, ContractRegistryError::MalformedTypeId(_)),
            "'{bad}' must be reported as malformed, got: {err:?}"
        );
    }
}

#[tokio::test]
async fn any_other_registry_failure_is_an_outage() {
    let registry = registry();
    registry.inject(
        Fault::on(Call::BatchGet).fail(CanonicalError::internal("connection reset").create()),
    );

    let err = adapter(&registry)
        .contract_schema(RegistryCaller::Platform, USER_SUBJECT)
        .await
        .expect_err("an internal registry failure must not resolve");
    assert!(
        matches!(err, ContractRegistryError::Unavailable(_)),
        "expected Unavailable, got: {err:?}"
    );
}

/// The client is looked up per call, so a hub that has no types-registry yet is
/// an outage rather than a panic or a bad request.
#[tokio::test]
async fn a_hub_without_a_registry_is_an_outage() {
    let adapter = GtsContractRegistry::new(Arc::new(ClientHub::default()));
    let err = adapter
        .contract_schema(RegistryCaller::Platform, USER_SUBJECT)
        .await
        .expect_err("no client means no answer");
    assert!(
        matches!(err, ContractRegistryError::Unavailable(_)),
        "expected Unavailable, got: {err:?}"
    );
}

fn request_caller() -> toolkit_security::SecurityContext {
    toolkit_security::SecurityContext::builder()
        .subject_id(uuid::Uuid::from_u128(7))
        .subject_tenant_id(uuid::Uuid::from_u128(42))
        .build()
        .expect("valid security context")
}

/// A request reads through the tenant API under its caller's context; the
/// platform through the platform API.
#[tokio::test]
async fn a_request_reads_as_its_caller_and_the_platform_as_itself() {
    let registry = registry();
    let adapter = adapter(&registry);
    let caller = request_caller();

    adapter
        .contract_schema(RegistryCaller::Request(&caller), MODEL_USAGE_RESOURCE)
        .await
        .expect("resolves for the caller");
    let contexts = registry.caller_contexts(Call::BatchGet);
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].subject_id(), caller.subject_id());
    assert_eq!(registry.platform_calls(Call::BatchGet), 0);

    adapter
        .contract_schema(RegistryCaller::Platform, MODEL_USAGE_RESOURCE)
        .await
        .expect("resolves for the platform");
    assert_eq!(registry.platform_calls(Call::BatchGet), 1);
    assert_eq!(registry.caller_contexts(Call::BatchGet).len(), 1);
}

/// A refusal of a request's caller is kept as answered; the same refusal of
/// the platform's own credential is not the caller's, and stays unavailable.
#[tokio::test]
async fn a_refusal_of_the_caller_is_kept_and_of_the_platform_is_unavailable() {
    for refusal in [
        CanonicalError::unauthenticated()
            .with_reason("TOKEN_EXPIRED")
            .create(),
        RegistryResource::permission_denied()
            .with_reason("FORBIDDEN")
            .create(),
    ] {
        let registry = registry();
        let adapter = adapter(&registry);
        let caller = request_caller();

        registry.inject(Fault::on(Call::BatchGet).first(1).fail(refusal.clone()));
        let err = adapter
            .contract_schema(RegistryCaller::Request(&caller), MODEL_USAGE_RESOURCE)
            .await
            .expect_err("refused");
        assert!(
            matches!(&err, ContractRegistryError::RefusedCaller(kept) if kept.to_string() == refusal.to_string()),
            "{err:?}"
        );

        registry.inject(Fault::on(Call::BatchGet).first(1).fail(refusal));
        let err = adapter
            .contract_schema(RegistryCaller::Platform, MODEL_USAGE_RESOURCE)
            .await
            .expect_err("refused");
        assert!(
            matches!(err, ContractRegistryError::Unavailable(_)),
            "{err:?}"
        );
    }
}

#[toolkit_canonical_errors::resource_error(gts_id!("cf.core.types_registry.entity.v1~"))]
struct RegistryResource;

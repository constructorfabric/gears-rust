//! Tests for the trait set a declaration read attaches.

use std::sync::Arc;

use serde_json::{Value, json};
use toolkit_canonical_errors::CanonicalError;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::DeclarationService;
use crate::domain::declaration::{Declaration, DeclarationStatus};
use crate::domain::error::DomainError;
use crate::domain::validation::TypeReader;
use crate::infra::registry_types::RegistryTypes;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::test_support::{context_for, hub_over};

const PLAIN: &str = "gts.cf.core.settings.type_plain_text.v1~";
const SECRET: &str = "gts.cf.core.settings.type_secret_string.v1~";
const UNKNOWN: &str = "gts.cf.core.settings.type_never_registered.v1~";

/// A registry that knows a type without traits and a type with one.
fn registry() -> Arc<MockTypesRegistry> {
    let registry = Arc::new(MockTypesRegistry::new());
    registry.seed(
        PLAIN,
        json!({
            "$id": format!("gts://{PLAIN}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "string"
        }),
    );
    registry.seed(
        SECRET,
        json!({
            "$id": format!("gts://{SECRET}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "string",
            "x-gts-traits-schema": {
                "type": "object",
                "properties": { "secret": { "type": "boolean" } }
            },
            "x-gts-traits": { "secret": true }
        }),
    );
    registry
}

fn service(registry: &Arc<MockTypesRegistry>) -> DeclarationService<DeclarationRepo> {
    DeclarationService::new(
        DeclarationRepo,
        Arc::new(RegistryTypes::new(hub_over(registry))),
    )
}

fn declaration(value_type_id: &str) -> Declaration {
    Declaration {
        id: Uuid::new_v4(),
        key: "gts.cf.core.settings.setting_type.v1~acme.settings.network.proxy.v1~".to_owned(),
        leaf_slug: "proxy".to_owned(),
        value_type_id: value_type_id.to_owned(),
        category_id: Uuid::nil(),
        scope_class: "local".to_owned(),
        mode: "standard".to_owned(),
        status: DeclarationStatus::Active,
        domain_affinity: None,
        licence_feature: None,
        owner_module: None,
        display_name: None,
        description: None,
        default_value: json!(""),
        has_secret_trait: false,
        data_classification: "public".to_owned(),
        requires_step_up: false,
        anonymous_exposable: false,
        source: "admin_authored".to_owned(),
        last_change_at: time::OffsetDateTime::UNIX_EPOCH,
        updated_at: time::OffsetDateTime::UNIX_EPOCH,
    }
}

/// The traits of one rendered declaration of a type.
async fn traits_of(value_type_id: &str) -> Value {
    service(&registry())
        .render_one(TypeReader::Service, declaration(value_type_id))
        .await
        .expect("rendered")
        .traits
}

#[tokio::test]
async fn a_type_without_traits_renders_an_empty_object_not_null() {
    assert_eq!(traits_of(PLAIN).await, json!({}));
}

#[tokio::test]
async fn a_type_the_registry_does_not_know_renders_an_empty_object() {
    assert_eq!(traits_of(UNKNOWN).await, json!({}));
}

#[tokio::test]
async fn a_page_carries_an_object_for_every_declaration_and_asks_the_registry_once() {
    let registry = registry();
    let rendered = service(&registry)
        .render(
            TypeReader::Service,
            vec![
                declaration(PLAIN),
                declaration(SECRET),
                declaration(UNKNOWN),
                declaration(SECRET),
            ],
        )
        .await
        .expect("rendered");
    let traits: Vec<Value> = rendered.into_iter().map(|r| r.traits).collect();
    assert_eq!(
        traits,
        [
            json!({}),
            json!({ "secret": true }),
            json!({}),
            json!({ "secret": true })
        ]
    );
    assert_eq!(registry.calls(Call::BatchGet), 1, "one read for the page");
}

#[tokio::test]
async fn a_registry_that_fails_the_batch_fails_the_page_and_is_no_absence_of_traits() {
    // A type the registry does not have renders without traits; a registry
    // that did not answer has said nothing about any type, and a `secret`
    // declaration rendered without its marker would be a wrong answer.
    let caller = context_for(Uuid::from_u128(0xa));
    let outage = || CanonicalError::service_unavailable().create();
    let refused = || {
        CanonicalError::unauthenticated()
            .with_reason("AUTHN_FAILED")
            .create()
    };
    for (error, reader, expected) in [
        (outage(), TypeReader::Caller(&caller), "unavailable"),
        (outage(), TypeReader::Service, "unavailable"),
        (refused(), TypeReader::Caller(&caller), "unauthenticated"),
        // The service's own identity refused is a fault of the deployment.
        (refused(), TypeReader::Service, "unavailable"),
    ] {
        let registry = registry();
        registry.inject(Fault::on(Call::BatchGet).fail(error));
        let failed = service(&registry)
            .render(reader, vec![declaration(PLAIN), declaration(SECRET)])
            .await
            .map(|page| page.len());
        let kind = match &failed {
            Err(DomainError::Unavailable { .. }) => "unavailable",
            Err(DomainError::Unauthenticated { .. }) => "unauthenticated",
            other => panic!("expected {expected}, got {other:?}"),
        };
        assert_eq!(kind, expected);
    }
}

#[tokio::test]
async fn a_request_reads_as_its_caller_and_the_services_own_work_as_the_service() {
    let registry = registry();
    let service = service(&registry);
    let caller = context_for(Uuid::from_u128(0xa));
    service
        .render_one(TypeReader::Caller(&caller), declaration(SECRET))
        .await
        .expect("rendered");
    let seen = registry.caller_contexts(Call::BatchGet);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].subject_id(), caller.subject_id());
    assert_eq!(seen[0].subject_tenant_id(), caller.subject_tenant_id());
    assert_eq!(registry.platform_calls(Call::BatchGet), 0);

    service
        .render_one(TypeReader::Service, declaration(SECRET))
        .await
        .expect("rendered");
    assert_eq!(registry.platform_calls(Call::BatchGet), 1);
    assert_eq!(registry.caller_contexts(Call::BatchGet).len(), 1);
}

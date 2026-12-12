//! Tests for the registration of setting types in the Types Registry.
//!
//! Over the registry's own test double, which answers the platform contract
//! as the registry does: what is pinned here is what this service makes of
//! the registry's answer for each document.

use std::sync::Arc;

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::SETTING_TYPE_BASE_V2;
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use types_registry_sdk::AdmissionFailureReason;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};

use super::SettingTypeRegistration;
use crate::domain::error::DomainError;
use crate::test_support::{registry_after_the_manifest, registry_taking_at_most};

fn key(name: &str) -> SettingKey {
    SettingKey::parse(&format!("{SETTING_TYPE_BASE_V2}cf.bss.pricing.{name}.v1~"))
        .expect("a well-formed key")
}

fn document(key: &SettingKey, title: &str) -> Value {
    json!({
        "$id": format!("gts://{key}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": title,
        "allOf": [{ "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") }],
        "x-gts-traits": { "scope_class": "local", "data_classification": "public" }
    })
}

fn handed_in(names: &[&str]) -> Vec<(SettingKey, Value)> {
    names
        .iter()
        .map(|name| (key(name), document(&key(name), name)))
        .collect()
}

/// A registration over a registry double bound in a hub of its own.
fn over_a_registry() -> (SettingTypeRegistration, Arc<MockTypesRegistry>) {
    let registry = registry_after_the_manifest();
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    (
        SettingTypeRegistration::new(hub, CancellationToken::new()),
        registry,
    )
}

#[tokio::test]
async fn each_document_is_registered_under_its_key_as_it_was_handed_in() {
    let (registration, registry) = over_a_registry();
    let documents = handed_in(&["default_timing", "default_gl"]);

    let answer = registration.register(&documents).await.expect("answers");

    assert_eq!(answer, vec![Ok(()), Ok(())]);
    for (key, document) in &documents {
        assert_eq!(registry.content(key.as_str()).as_ref(), Some(document));
    }
}

#[tokio::test]
async fn the_same_documents_again_are_held_already_and_nothing_is_submitted() {
    let (registration, registry) = over_a_registry();
    let documents = handed_in(&["default_timing"]);
    registration.register(&documents).await.expect("answers");
    let submitted = registry.registered().len();

    let answer = registration.register(&documents).await.expect("answers");

    assert_eq!(answer, vec![Ok(())]);
    assert_eq!(
        registry.registered().len(),
        submitted,
        "a start over the same types writes nothing to the registry"
    );
}

#[tokio::test]
async fn a_changed_document_is_submitted_as_a_revision_of_the_type() {
    let (registration, registry) = over_a_registry();
    registration
        .register(&handed_in(&["default_timing"]))
        .await
        .expect("answers");
    let timing = key("default_timing");
    let revised = document(&timing, "Billing timing by default");

    let answer = registration
        .register(&[(timing.clone(), revised.clone())])
        .await
        .expect("answers");

    assert_eq!(answer, vec![Ok(())]);
    assert_eq!(registry.content(timing.as_str()), Some(revised));
}

#[tokio::test]
async fn a_document_the_registry_refuses_is_answered_with_its_reason_and_costs_no_other() {
    let (registration, registry) = over_a_registry();
    let documents = handed_in(&["default_timing", "default_gl", "default_tax_category"]);
    registry.reject(
        key("default_gl").as_str(),
        AdmissionFailureReason::IncompatibleWithBaseline,
    );

    let answer = registration.register(&documents).await.expect("answers");

    assert_eq!(answer[0], Ok(()));
    let why = answer[1].as_ref().expect_err("refused by the registry");
    assert!(
        why.contains(&AdmissionFailureReason::IncompatibleWithBaseline.to_string()),
        "the registry's reason reaches the caller: {why}"
    );
    assert_eq!(answer[2], Ok(()));
    assert!(registry.content(key("default_timing").as_str()).is_some());
    assert!(registry.content(key("default_gl").as_str()).is_none());
    assert!(
        registry
            .content(key("default_tax_category").as_str())
            .is_some()
    );
}

#[tokio::test]
async fn a_document_that_names_a_type_the_registry_does_not_hold_is_refused_not_waited_for() {
    let (registration, registry) = over_a_registry();
    let documents = handed_in(&["default_timing", "default_gl"]);
    registry.depends_on(key("default_gl").as_str(), "gts.cf.bss.pricing.money.v1~");

    let answer = registration.register(&documents).await.expect("answers");

    assert_eq!(answer[0], Ok(()));
    assert!(answer[1].is_err(), "{:?}", answer[1]);
}

#[tokio::test]
async fn a_document_that_waits_for_another_of_the_call_is_registered_beside_a_refused_one() {
    // One refusal ends the registry's work on a call, with a document that
    // names another of the same call still waiting for it.
    let (registration, registry) = over_a_registry();
    let documents = handed_in(&["default_gl", "default_timing", "default_tax_category"]);
    registry.depends_on(key("default_gl").as_str(), key("default_timing").as_str());
    registry.reject(
        key("default_tax_category").as_str(),
        AdmissionFailureReason::InvalidSchema,
    );

    let answer = registration.register(&documents).await.expect("answers");

    assert_eq!(answer[0], Ok(()), "what it waited for came with the call");
    assert_eq!(answer[1], Ok(()));
    assert!(answer[2].is_err(), "{:?}", answer[2]);
    assert!(registry.content(key("default_gl").as_str()).is_some());
}

#[tokio::test]
async fn a_registration_given_up_is_a_failed_call_and_no_admission() {
    let registry = registry_after_the_manifest();
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    let stopping = CancellationToken::new();
    stopping.cancel();
    let registration = SettingTypeRegistration::new(hub, stopping);

    let failed = registration
        .register(&handed_in(&["default_timing"]))
        .await
        .expect_err("the registry gave no answer for the document");

    assert!(
        matches!(failed, DomainError::Unavailable { .. }),
        "{failed:?}"
    );
    assert!(
        registry.content(key("default_timing").as_str()).is_none(),
        "nothing was submitted for a call given up before it was made"
    );
}

#[tokio::test]
async fn a_registry_that_does_not_answer_fails_the_call() {
    let (registration, registry) = over_a_registry();
    registry.inject(Fault::on(Call::BatchGet).fail(CanonicalError::service_unavailable().create()));

    let failed = registration
        .register(&handed_in(&["default_timing"]))
        .await
        .expect_err("nothing is known of the document");

    assert!(
        matches!(failed, DomainError::Unavailable { .. }),
        "{failed:?}"
    );
}

#[tokio::test]
async fn a_hub_with_no_registry_fails_the_call() {
    let registration =
        SettingTypeRegistration::new(Arc::new(ClientHub::new()), CancellationToken::new());

    let failed = registration
        .register(&handed_in(&["default_timing"]))
        .await
        .expect_err("no registry to register with");

    assert!(
        matches!(failed, DomainError::Unavailable { .. }),
        "{failed:?}"
    );
}

#[tokio::test]
async fn nothing_to_register_asks_for_no_registry() {
    // A call whose every document was refused before this step.
    let registration =
        SettingTypeRegistration::new(Arc::new(ClientHub::new()), CancellationToken::new());

    assert_eq!(registration.register(&[]).await.expect("answers"), vec![]);
}

#[tokio::test]
async fn a_registry_that_takes_fewer_documents_a_request_is_asked_in_smaller_requests() {
    // The limit is the registry operator's, and the registry does not tell a
    // caller what it is: a call of five documents reaches a registry that
    // takes two a request, and one that takes one.
    for limit in [2, 1] {
        let registry = registry_taking_at_most(limit);
        let hub = Arc::new(ClientHub::new());
        registry.install(&hub);
        let registration = SettingTypeRegistration::new(hub, CancellationToken::new());
        let documents = handed_in(&["a", "b", "c", "d", "e"]);

        let answer = registration.register(&documents).await.expect("answers");

        assert_eq!(answer, vec![Ok(()); 5], "at most {limit} a request");
        for (key, document) in &documents {
            assert_eq!(
                registry.content(key.as_str()).as_ref(),
                Some(document),
                "at most {limit} a request"
            );
        }
    }
}

#[tokio::test]
async fn a_request_refused_for_another_reason_is_not_made_smaller_for_ever() {
    // One document a request is as small as a request gets: a registry that
    // refuses that too has not answered, and the call fails.
    let registry = registry_taking_at_most(0);
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    let registration = SettingTypeRegistration::new(hub, CancellationToken::new());

    let failed = registration
        .register(&handed_in(&["a", "b", "c"]))
        .await
        .expect_err("no answer");

    assert!(
        matches!(failed, DomainError::Unavailable { .. }),
        "{failed:?}"
    );
}

//! Tests for the composed setting-type schema.

use serde_json::json;
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::SETTING_TYPE_BASE;

use super::setting_type_schema;

#[test]
fn a_setting_type_derives_from_the_base_and_narrows_the_payload() {
    let key = SettingKey::contributed(
        "cf",
        "settings_demo",
        "network",
        "proxy_enabled",
        std::num::NonZeroU32::new(1).expect("non-zero"),
    )
    .expect("key");
    let schema = setting_type_schema(&key, "gts.cf.core.settings.type_bool_flag.v1~");
    assert_eq!(schema["$id"], json!(format!("gts://{key}")));
    assert_eq!(
        schema["allOf"],
        json!([{ "$ref": format!("gts://{SETTING_TYPE_BASE}") }])
    );
    assert_eq!(
        schema["properties"]["payload"],
        json!({ "$ref": "gts://gts.cf.core.settings.type_bool_flag.v1~" })
    );
}

#[test]
fn a_setting_type_carries_no_default() {
    // The Schema Default lives in the declaration alone; a `default` here would
    // be a second home the two could drift between.
    let key = SettingKey::compose("acme", "network", "enable_proxy").expect("key");
    let schema = setting_type_schema(&key, "gts.cf.core.settings.type_bool_flag.v1~");
    assert!(schema.get("default").is_none());
    assert!(schema["properties"]["payload"].get("default").is_none());
}

mod registration {
    //! What the registry holds after a registration, and what one is refused
    //! for: the held type and a concurrent writer's are never overwritten with
    //! another value type.

    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{Value, json};
    use settings_service_sdk::SettingKey;
    use settings_service_sdk::catalogue::{BOOL_FLAG, STRING};
    use toolkit_canonical_errors::CanonicalError;
    use types_registry_sdk::AdmissionFailureReason as Reason;
    use types_registry_sdk::testing_platform::{
        Call, Fault, MockTypesRegistry, ProtocolFault, Seed,
    };

    use super::super::{TypesRegistryRegistrar, setting_type_schema};
    use crate::domain::contribution::SettingTypeRegistrar as _;
    use crate::domain::error::DomainError;
    use crate::test_support::hub_over;

    fn key() -> SettingKey {
        SettingKey::compose("acme", "network", "enable_proxy").expect("key")
    }

    /// A registry holding what this gear publishes: the bases and the
    /// catalogue.
    fn registry() -> Arc<MockTypesRegistry> {
        let registry = Arc::new(MockTypesRegistry::new());
        registry.seed_inventory();
        registry
    }

    /// The same document as registered now, but for its description: what an
    /// earlier build of this gear may have written.
    fn earlier(value_type_id: &str) -> Value {
        let mut schema = setting_type_schema(&key(), value_type_id);
        schema["description"] = json!("An earlier wording.");
        schema
    }

    async fn register(registry: &Arc<MockTypesRegistry>) -> Result<(), DomainError> {
        TypesRegistryRegistrar::new(hub_over(registry))
            .register_setting_type(&key(), BOOL_FLAG)
            .await
    }

    fn assert_conflict(outcome: &Result<(), DomainError>, mentions: &[&str]) {
        match outcome {
            Err(DomainError::Conflict { detail }) => {
                for text in mentions {
                    assert!(detail.contains(text), "`{text}` in: {detail}");
                }
            }
            other => panic!("expected the conflict, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_new_type_is_created_and_a_retry_writes_nothing() {
        // The retry is a declaration whose insert failed after its type was
        // registered: the type is there, and is reused.
        let registry = registry();
        register(&registry).await.expect("registered");
        let wanted = setting_type_schema(&key(), BOOL_FLAG);
        assert_eq!(registry.content(key().as_str()), Some(wanted.clone()));
        let submitted = registry.registered();
        assert_eq!(submitted.len(), 1);
        assert_eq!(submitted[0].expected_resource_version, None);
        assert_eq!(registry.platform_calls(Call::Register), 1);

        register(&registry).await.expect("a retry reuses the type");
        assert_eq!(registry.registered().len(), 1, "nothing written again");
    }

    #[tokio::test]
    async fn a_type_held_for_another_value_type_is_a_conflict_and_is_left_as_it_is() {
        // The schema at the key says the payload conforms to one value type; a
        // declaration about to be inserted names another. Accepting that, or
        // replacing the document, would leave the registered type and the
        // declaration disagreeing with no sign.
        let registry = registry();
        let held = setting_type_schema(&key(), STRING);
        registry.seed(key().as_str(), held.clone());
        assert_conflict(&register(&registry).await, &[STRING, BOOL_FLAG]);
        assert_eq!(registry.content(key().as_str()), Some(held));
        assert_eq!(registry.calls(Call::Register), 0, "nothing was submitted");
    }

    #[tokio::test]
    async fn a_type_deleted_from_the_registry_is_told_from_any_other_conflict() {
        // Found deleted on the read, or deleted between the read and the
        // write: either way no retry registers it.
        let found = registry();
        found.seed_entity(
            Seed::new(key().as_str(), setting_type_schema(&key(), BOOL_FLAG)).deleted(),
        );
        let raced = registry();
        raced.reject(key().as_str(), Reason::EntityDeleted);
        for (registry, submissions) in [(found, 0), (raced, 1)] {
            match register(&registry).await {
                Err(DomainError::SettingTypeDeleted { detail }) => {
                    assert!(detail.contains(key().as_str()), "{detail}");
                    assert!(detail.contains("deleted"), "{detail}");
                }
                other => panic!("expected the deleted type, got {other:?}"),
            }
            assert_eq!(registry.calls(Call::Register), submissions);
        }
    }

    #[tokio::test]
    async fn a_value_type_at_major_0_is_refused_for_the_value_type() {
        let registry = registry();
        registry.reject(key().as_str(), Reason::StableRefsMajorZero);
        match register(&registry).await {
            Err(DomainError::Validation {
                field,
                code,
                message,
            }) => {
                assert_eq!(field, "value_type_id");
                assert_eq!(code, crate::field::VALUE_TYPE_UNSUPPORTED);
                assert!(message.contains(BOOL_FLAG), "{message}");
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert_eq!(registry.calls(Call::Register), 1, "not tried again");
    }

    #[tokio::test]
    async fn an_earlier_document_of_the_same_value_type_is_updated_from_the_version_read() {
        let registry = registry();
        registry.seed_entity(Seed::new(key().as_str(), earlier(BOOL_FLAG)).version(7));
        register(&registry).await.expect("updated");
        assert_eq!(
            registry.content(key().as_str()),
            Some(setting_type_schema(&key(), BOOL_FLAG))
        );
        let submitted = registry.registered();
        assert_eq!(submitted.len(), 1);
        assert_eq!(submitted[0].expected_resource_version, Some(7));
    }

    #[tokio::test]
    async fn a_concurrent_writer_of_another_value_type_wins_and_is_not_overwritten() {
        // The other writer lands between the read and the write, both when the
        // key was free and when it held an earlier document of the same type.
        for held in [None, Some(earlier(BOOL_FLAG))] {
            let registry = registry();
            if let Some(held) = held {
                registry.seed(key().as_str(), held);
            }
            let theirs = setting_type_schema(&key(), STRING);
            registry.race_next_submit(key().as_str(), theirs.clone());
            assert_conflict(&register(&registry).await, &[STRING, BOOL_FLAG]);
            assert_eq!(registry.content(key().as_str()), Some(theirs));
            assert_eq!(registry.registered().len(), 1, "no second attempt");
        }
    }

    #[tokio::test]
    async fn a_concurrent_writer_of_the_same_type_is_the_success_of_both() {
        let registry = registry();
        registry.race_next_submit(key().as_str(), setting_type_schema(&key(), BOOL_FLAG));
        register(&registry).await.expect("the type is registered");
        assert_eq!(registry.registered().len(), 1);
    }

    #[tokio::test]
    async fn a_failure_of_the_registry_may_pass_and_a_refused_document_is_a_fault() {
        for (reason, unavailable) in [
            (Reason::SystemFailure, true),
            (Reason::DependencyNotFound, true),
            (Reason::DependencyDeleted, true),
            (Reason::InvalidSchema, false),
            (Reason::IncompatibleWithBaseline, false),
        ] {
            let registry = registry();
            registry.reject(key().as_str(), reason.clone());
            let failed = register(&registry).await.expect_err("not admitted");
            match (&failed, unavailable) {
                (DomainError::Unavailable { .. }, true) | (DomainError::Internal { .. }, false) => {
                }
                _ => panic!("{reason:?}: {failed:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_registry_that_cannot_be_read_or_written_is_unavailable() {
        for call in [Call::BatchGet, Call::Register] {
            let registry = registry();
            registry.inject(Fault::on(call).fail(CanonicalError::service_unavailable().create()));
            let failed = register(&registry).await.expect_err("down");
            assert!(
                matches!(failed, DomainError::Unavailable { .. }),
                "{call:?}: {failed:?}"
            );
        }
    }

    /// The registry's refusal of a vendor its policy does not name, as it goes
    /// over the wire.
    fn vendor_refused() -> CanonicalError {
        #[toolkit_canonical_errors::resource_error(gts::gts_id!("cf.core.types_registry.entity.v1~"))]
        struct Entity;
        Entity::failed_precondition()
            .with_resource(key().to_string())
            .with_precondition_violation(
                "<default>",
                "vendor `acme` is not allowed",
                types_registry_sdk::precondition::REGISTRATION_POLICY_ALLOWED_VENDORS,
            )
            .create()
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_vendor_the_policy_does_not_admit_is_refused_and_never_an_outage() {
        // A retry of the same request is refused again until the operator
        // opens the region: the caller is told which field, the operator's log
        // what the policy said.
        let registry = registry();
        registry.inject(Fault::on(Call::Register).fail(vendor_refused()));
        match register(&registry).await {
            Err(DomainError::Validation {
                field,
                code,
                message,
            }) => {
                assert_eq!(field, "vendor");
                assert_eq!(code, crate::field::VENDOR_NOT_ADMITTED);
                assert!(message.contains("registration_policy"), "{message}");
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert_eq!(registry.calls(Call::Register), 1, "not tried again");
        assert!(logs_contain("vendor `acme` is not allowed"));
        assert!(logs_contain("REGISTRATION_POLICY_ALLOWED_VENDORS"));
    }

    #[tokio::test]
    async fn an_operation_that_does_not_decide_the_type_is_never_a_registration() {
        for fault in [
            ProtocolFault::DropOperationItems,
            ProtocolFault::PreviewSuccesses,
            ProtocolFault::MisnumberPolls,
        ] {
            let registry = registry();
            registry.protocol_fault(fault);
            assert!(register(&registry).await.is_err(), "{fault:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_registration_is_bounded_whichever_step_does_not_answer() {
        // The registrar runs inside the transaction that inserts the
        // declaration: one bound holds over the reads, the write and the polls
        // together.
        let hour = Duration::from_secs(3600);
        let stalled = |call| {
            let registry = registry();
            registry.inject(Fault::on(call).delay(hour));
            registry
        };
        let undecided = {
            let registry = Arc::new(MockTypesRegistry::new().completing_after(u32::MAX));
            registry.seed_inventory();
            registry
        };
        for registry in [
            stalled(Call::BatchGet),
            stalled(Call::Register),
            stalled(Call::GetOperation),
            undecided,
        ] {
            let started = tokio::time::Instant::now();
            let outcome = TypesRegistryRegistrar::new(hub_over(&registry))
                .with_timeout(Duration::from_secs(3))
                .register_setting_type(&key(), BOOL_FLAG)
                .await;
            assert!(
                matches!(outcome, Err(DomainError::Unavailable { .. })),
                "{outcome:?}"
            );
            assert!(started.elapsed() <= Duration::from_secs(3));
        }
    }
}

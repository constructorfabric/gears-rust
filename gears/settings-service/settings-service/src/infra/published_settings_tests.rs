//! Settings declared by their own published types, end to end over an
//! in-memory database and the registry SDK's in-memory platform client.
//!
//! The client resolves a seeded type the way the registry does — the parent
//! chain inlined, the traits merged with the base's defaults — so what the
//! adapter reads here is what it reads in production; admission of the type
//! itself is the real registry's, exercised in `tests/gts_admission_test.rs`.

use std::sync::Arc;

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::api::SettingsContributionClient;
use settings_service_sdk::gts::SETTING_TYPE_BASE_V2;
use settings_service_sdk::models::{ContributedDeclaration, ReconcileResult, ScopeClass};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::{DBProvider, DbError};
use toolkit_security::{AccessScope, SecurityContext};
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry, Seed};
use uuid::Uuid;

use super::RegistryPublishedSettings;
use crate::domain::category::{CategoryKey, CategoryRepository};
use crate::domain::contribution::{ContributionService, reason};
use crate::domain::declaration::{Declaration, DeclarationRepository, DeclarationStatus};
use crate::domain::validation::TypeValidator;
use crate::domain::value::ValueRepository;
use crate::field;
use crate::infra::contribution_client::{ContributionClient, PublishedSettingsPass};
use crate::infra::storage::category_repo::CategoryRepo;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::infra::storage::value_repo::ValueRepo;
use crate::infra::type_validator::GtsTypeValidator;
use crate::test_support::{
    FakeSource, RecordingAudit, RecordingPublisher, RecordingRegistrar, sqlite_provider,
};

const BOOL: &str = "gts.cf.core.settings.type_bool_flag.v1~";

fn key(derived: &str) -> SettingKey {
    SettingKey::parse(&format!("{SETTING_TYPE_BASE_V2}{derived}")).expect("a well-formed key")
}

fn timing() -> SettingKey {
    key("cf.bss.pricing.default_timing.v1~")
}

/// What every type here says of itself beyond its value.
fn local() -> Value {
    json!({ "scope_class": "local", "data_classification": "public" })
}

/// A setting type as a gear authors it: `value` is the schema of its value.
fn setting_type(key: &SettingKey, title: &str, value: Value, traits: Value) -> Value {
    let mut document = json!({
        "$id": format!("gts://{key}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": title,
        "description": "A setting declared by its own type.",
        "allOf": [{ "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") }]
    });
    let fields = document.as_object_mut().expect("an object");
    fields.insert(
        "properties".to_owned(),
        Value::Object(serde_json::Map::from_iter([("value".to_owned(), value)])),
    );
    fields.insert("x-gts-traits".to_owned(), traits);
    document
}

/// The value of the timing setting, with `default` for its one field.
fn timing_value(choices: &[&str], default: &str) -> Value {
    json!({
        "type": "object",
        "required": ["timing"],
        "properties": {
            "timing": { "type": "string", "enum": choices, "default": default }
        },
        "additionalProperties": false
    })
}

fn timing_type(title: &str) -> Value {
    setting_type(
        &timing(),
        title,
        timing_value(&["advance", "arrears"], "advance"),
        local(),
    )
}

struct Harness {
    db: Arc<DBProvider<DbError>>,
    registry: Arc<MockTypesRegistry>,
    client: ContributionClient<DeclarationRepo, CategoryRepo, ValueRepo, Arc<RecordingAudit>>,
    validator: Arc<dyn TypeValidator>,
    audit: Arc<RecordingAudit>,
    registrar: Arc<RecordingRegistrar>,
    events: Arc<RecordingPublisher>,
}

impl Harness {
    /// A registry holding what this gear publishes — the two setting bases
    /// and the value-type catalogue — and nothing of any other gear's.
    async fn new() -> Self {
        let registry = Arc::new(MockTypesRegistry::new());
        registry.seed_inventory();
        Self::over(sqlite_provider().await, registry)
    }

    fn over(db: Arc<DBProvider<DbError>>, registry: Arc<MockTypesRegistry>) -> Self {
        let published = Arc::new(RegistryPublishedSettings::new(Arc::clone(&registry) as _));
        let validator: Arc<dyn TypeValidator> = Arc::new(
            GtsTypeValidator::new(FakeSource::default().with_type(
                BOOL,
                json!({ "$id": format!("gts://{BOOL}"), "type": "boolean" }),
            ))
            .with_published_types(Arc::clone(&published) as _),
        );
        let audit = Arc::new(RecordingAudit::default());
        let registrar = Arc::new(RecordingRegistrar::default());
        let service = Arc::new(ContributionService::new(
            DeclarationRepo,
            CategoryRepo,
            ValueRepo,
            Arc::clone(&validator),
            Arc::clone(&registrar) as Arc<dyn crate::domain::contribution::SettingTypeRegistrar>,
            Arc::clone(&audit),
        ));
        let events = Arc::new(RecordingPublisher::default());
        let client = ContributionClient::new(
            Arc::clone(&db),
            service,
            Arc::new(crate::domain::resolution::EffectiveCache::new(
                std::time::Duration::from_secs(30),
            )),
            Arc::clone(&events) as Arc<dyn crate::domain::ports::ChangePublisher>,
        )
        .with_published_settings(published);
        Self {
            db,
            registry,
            client,
            validator,
            audit,
            registrar,
            events,
        }
    }

    fn publish(&self, key: &SettingKey, content: Value) {
        self.registry.seed(key.as_str(), content);
    }

    fn delete(&self, key: &SettingKey, content: Value) {
        self.registry
            .seed_entity(Seed::new(key.as_str(), content).deleted());
    }

    async fn pass(&self) -> ReconcileResult {
        PublishedSettingsPass::run(&self.client)
            .await
            .expect("the pass succeeds")
    }

    async fn stored(&self, key: &SettingKey) -> Option<Declaration> {
        let conn = self.db.conn().expect("connection");
        DeclarationRepo
            .find_by_key(&conn, &AccessScope::allow_all(), key.as_str())
            .await
            .expect("lookup")
    }

    async fn declared(&self, key: &SettingKey) -> Declaration {
        self.stored(key).await.expect("the setting is declared")
    }

    async fn set_value(&self, declaration_id: Uuid, tenant_id: Uuid, value: Value) {
        let conn = self.db.conn().expect("connection");
        ValueRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                crate::domain::value::ValueDraft {
                    declaration_id,
                    tenant_id,
                    value: Some(value),
                    secret_ref: None,
                    data_classification: "public".to_owned(),
                    needs_review: false,
                    needs_review_detail: None,
                    set_by: "an-admin".to_owned(),
                    set_by_tenant: None,
                },
            )
            .await
            .expect("value row");
    }

    fn audit_count(&self) -> usize {
        self.audit.records.lock().expect("lock").len()
    }
}

fn codes(result: &ReconcileResult) -> Vec<&str> {
    result.errors.iter().map(|e| e.code.as_str()).collect()
}

fn counts(result: &ReconcileResult) -> (usize, usize, usize, usize) {
    (
        result.registered,
        result.updated,
        result.retired,
        result.reactivated,
    )
}

#[tokio::test]
async fn a_published_type_becomes_a_declaration() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));

    let result = h.pass().await;

    assert_eq!(counts(&result), (1, 0, 0, 0));
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let declared = h.declared(&timing()).await;
    assert_eq!(
        declared.value_type_id,
        timing().as_str(),
        "the setting's own type is the type of its value"
    );
    assert_eq!(declared.default_value, json!({ "timing": "advance" }));
    assert_eq!(declared.scope_class, "local");
    assert_eq!(declared.mode, "standard");
    assert_eq!(declared.data_classification, "public");
    assert!(
        declared.requires_step_up,
        "a type that says nothing is protected"
    );
    assert!(!declared.anonymous_exposable);
    assert_eq!(
        declared.display_name.as_deref(),
        Some("Default billing timing")
    );
    assert_eq!(
        declared.description.as_deref(),
        Some("A setting declared by its own type.")
    );
    assert_eq!(declared.source, "module_contributed");
    assert_eq!(declared.owner_module.as_deref(), Some("cf.bss"));
    assert_eq!(declared.status, DeclarationStatus::Active);

    let conn = h.db.conn().expect("connection");
    let category = CategoryRepo
        .find_by_key(
            &conn,
            &AccessScope::allow_all(),
            &CategoryKey::parse("pricing").expect("slug"),
        )
        .await
        .expect("lookup");
    assert!(
        category.is_some(),
        "the category of the key is created on first use"
    );
}

#[tokio::test]
async fn the_gears_own_type_is_never_composed_again() {
    // The registrar composes a type for a setting declared by a call. Here
    // the type is the gear's, in the registry already: registering another
    // document under its id would be this service overwriting it.
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));

    h.pass().await;

    assert!(h.registrar.registered.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_registry_with_no_published_setting_declares_nothing() {
    // The base matches its own pattern and the catalogue sits beside it:
    // neither is a setting, and neither is reported as a fault.
    let h = Harness::new().await;

    let result = h.pass().await;

    assert_eq!(result, ReconcileResult::default());
}

#[tokio::test]
async fn a_second_pass_over_the_same_types_changes_nothing() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let recorded = h.audit_count();
    let announced = h.events.events.lock().expect("lock").len();

    let result = h.pass().await;

    assert_eq!(result, ReconcileResult::default());
    assert_eq!(
        h.audit_count(),
        recorded,
        "nothing changed, nothing recorded"
    );
    assert_eq!(h.events.events.lock().expect("lock").len(), announced);
}

#[tokio::test]
async fn a_changed_title_is_updated_in_place() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let before = h.declared(&timing()).await;

    h.publish(&timing(), timing_type("Billing timing by default"));
    let result = h.pass().await;

    assert_eq!(counts(&result), (0, 1, 0, 0));
    let after = h.declared(&timing()).await;
    assert_eq!(after.id, before.id);
    assert_eq!(
        after.display_name.as_deref(),
        Some("Billing timing by default")
    );
}

#[tokio::test]
async fn a_changed_default_at_the_same_major_is_refused_and_the_row_kept() {
    // The rule a contributed declaration lives under: a behavior-affecting
    // change is carried by a new major, never slipped in by an unattended pass.
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;

    h.publish(
        &timing(),
        setting_type(
            &timing(),
            "Default billing timing",
            timing_value(&["advance", "arrears"], "arrears"),
            local(),
        ),
    );
    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::BEHAVIOR_AFFECTING_CHANGE]);
    assert_eq!(
        h.declared(&timing()).await.default_value,
        json!({ "timing": "advance" })
    );
}

#[tokio::test]
async fn a_new_field_without_a_default_is_taken_at_the_same_major() {
    // The registry admits the wider type as a revision; the Schema Default is
    // what it was, so nothing about the declaration changes and a value that
    // carries the new field passes.
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;

    let mut wider = timing_value(&["advance", "arrears"], "advance");
    wider["properties"]["note"] = json!({ "type": "string" });
    h.publish(
        &timing(),
        setting_type(&timing(), "Default billing timing", wider, local()),
    );
    let result = h.pass().await;

    assert_eq!(result, ReconcileResult::default());
    let accepted = h
        .validator
        .validate_value(
            timing().as_str(),
            &json!({ "timing": "arrears", "note": "x" }),
        )
        .await
        .expect("validates");
    assert!(accepted.is_accepted(), "{:?}", accepted.violations);
}

#[tokio::test]
async fn a_type_that_makes_no_declaration_is_reported_and_the_others_are_declared() {
    let h = Harness::new().await;
    let broken = key("cf.bss.pricing.per_user.v1~");
    let mut per_user = setting_type(&broken, "Per user", json!({ "type": "object" }), local());
    per_user["required"] = json!(["subject_type", "subject_id"]);
    h.publish(&broken, per_user);
    h.publish(&timing(), timing_type("Default billing timing"));

    let result = h.pass().await;

    assert_eq!(result.registered, 1);
    assert_eq!(codes(&result), [reason::RECORD_FIELD_CONSTRAINED]);
    assert_eq!(result.errors[0].key, broken.as_str());
    assert!(h.stored(&broken).await.is_none());
    assert!(h.stored(&timing()).await.is_some());
}

#[tokio::test]
async fn a_default_that_fails_the_types_own_value_is_refused() {
    let h = Harness::new().await;
    h.publish(
        &timing(),
        setting_type(
            &timing(),
            "Default billing timing",
            timing_value(&["advance", "arrears"], "weekly"),
            local(),
        ),
    );

    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::DEFAULT_INVALID]);
    assert!(h.stored(&timing()).await.is_none());
}

#[tokio::test]
async fn a_required_field_without_a_default_leaves_no_valid_schema_default() {
    let h = Harness::new().await;
    h.publish(
        &timing(),
        setting_type(
            &timing(),
            "Default billing timing",
            json!({
                "type": "object",
                "required": ["timing"],
                "properties": { "timing": { "type": "string" } }
            }),
            local(),
        ),
    );

    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::DEFAULT_INVALID]);
    assert!(h.stored(&timing()).await.is_none());
}

#[tokio::test]
async fn a_field_may_take_its_shape_from_a_catalogue_type() {
    let h = Harness::new().await;
    let flag = key("cf.bss.pricing.rounding.v1~");
    h.publish(
        &flag,
        setting_type(
            &flag,
            "Rounding",
            json!({
                "type": "object",
                "properties": {
                    "enabled": { "$ref": format!("gts://{BOOL}"), "default": true }
                },
                "additionalProperties": false
            }),
            json!({ "scope_class": "cascading", "data_classification": "public" }),
        ),
    );

    let result = h.pass().await;

    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(
        h.declared(&flag).await.default_value,
        json!({ "enabled": true })
    );
    let accepted = h
        .validator
        .validate_value(flag.as_str(), &json!({ "enabled": false }))
        .await
        .expect("validates");
    assert!(accepted.is_accepted(), "{:?}", accepted.violations);
    let refused = h
        .validator
        .validate_value(flag.as_str(), &json!({ "enabled": "yes" }))
        .await
        .expect("validates");
    assert_eq!(refused.violations.len(), 1, "{:?}", refused.violations);
    assert_eq!(refused.violations[0].field, "value/enabled");
}

#[tokio::test]
async fn a_value_is_checked_against_the_value_of_the_settings_own_type() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));

    let accepted = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "arrears" }))
        .await
        .expect("validates");
    assert!(accepted.is_accepted(), "{:?}", accepted.violations);

    let refused = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "weekly" }))
        .await
        .expect("validates");
    assert_eq!(refused.violations.len(), 1, "{:?}", refused.violations);
    assert_eq!(
        refused.violations[0].field, "value/timing",
        "the position is the value's own, without the record around it"
    );
    assert_eq!(refused.violations[0].code, field::VALUE_SCHEMA);
    assert!(
        !refused.violations[0].message.contains("weekly"),
        "the refused value is not repeated: {}",
        refused.violations[0].message
    );
}

#[tokio::test]
async fn a_value_that_is_no_object_is_refused_whatever_the_type_says_of_its_fields() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));

    for bare in [json!("arrears"), json!(true), json!(["arrears"]), json!(7)] {
        let refused = h
            .validator
            .validate_value(timing().as_str(), &bare)
            .await
            .expect("validates");
        assert!(!refused.is_accepted(), "{bare}");
        assert!(
            refused
                .violations
                .iter()
                .all(|violation| violation.field == "value"),
            "{bare}: {:?}",
            refused.violations
        );
    }
}

#[tokio::test]
async fn a_type_that_refuses_the_record_itself_is_a_fault_of_the_type() {
    // The type names another setting in `type`: no value could pass, and the
    // refusal says so of the type instead of pointing into the value.
    let h = Harness::new().await;
    let mut content = timing_type("Default billing timing");
    content["allOf"] = json!([
        { "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") },
        { "properties": { "type": { "const": "gts.cf.core.settings.setting_type.v2~cf.x.y.z.v1~" } } }
    ]);
    h.publish(&timing(), content);

    let refused = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "arrears" }))
        .await
        .expect("validates");

    assert_eq!(refused.violations.len(), 1, "{:?}", refused.violations);
    assert_eq!(refused.violations[0].field, "value_type_id");
    assert_eq!(refused.violations[0].code, field::VALUE_TYPE_MALFORMED);
    assert_eq!(codes(&h.pass().await), [reason::DEFAULT_INVALID]);
}

#[tokio::test]
async fn a_fault_deep_inside_a_value_names_its_position() {
    let h = Harness::new().await;
    let limits = key("cf.bss.pricing.limits.v1~");
    h.publish(
        &limits,
        setting_type(
            &limits,
            "Limits",
            json!({
                "type": "object",
                "properties": {
                    "invoice": {
                        "type": "object",
                        "properties": { "lines": { "type": "integer", "minimum": 1, "default": 10 } },
                        "additionalProperties": false
                    }
                },
                "additionalProperties": false
            }),
            local(),
        ),
    );

    let refused = h
        .validator
        .validate_value(limits.as_str(), &json!({ "invoice": { "lines": 0 } }))
        .await
        .expect("validates");

    assert_eq!(refused.violations.len(), 1, "{:?}", refused.violations);
    assert_eq!(refused.violations[0].field, "value/invoice/lines");
}

#[tokio::test]
async fn a_key_no_type_is_published_under_is_an_unknown_type() {
    let h = Harness::new().await;

    let result = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "advance" }))
        .await
        .expect("validates");

    assert_eq!(result.violations.len(), 1);
    assert_eq!(result.violations[0].field, "value_type_id");
    assert_eq!(result.violations[0].code, field::VALUE_TYPE_UNKNOWN);
    assert!(
        h.validator.resolve_traits(timing().as_str()).await.is_err(),
        "an unknown type has no traits, never an empty set"
    );
}

#[tokio::test]
async fn the_traits_of_a_type_declared_setting_are_its_own_with_the_defaults() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));

    let traits = h
        .validator
        .resolve_traits(timing().as_str())
        .await
        .expect("resolves");

    assert!(!traits.secret);
    assert_eq!(traits.raw["secret"], json!(false));
    assert_eq!(traits.raw["scope_class"], json!("local"));
    assert_eq!(traits.raw["requires_step_up"], json!(true));
}

#[tokio::test]
async fn a_secret_classification_makes_the_setting_secret_and_takes_only_an_empty_default() {
    let h = Harness::new().await;
    let secret = || json!({ "scope_class": "global", "data_classification": "secret" });
    let token = key("cf.bss.pricing.gateway.v1~");
    h.publish(
        &token,
        setting_type(
            &token,
            "Gateway",
            json!({ "type": "object", "properties": { "token": { "type": "string" } } }),
            secret(),
        ),
    );
    let leaked = key("cf.bss.pricing.leaked.v1~");
    h.publish(
        &leaked,
        setting_type(
            &leaked,
            "Leaked",
            json!({
                "type": "object",
                "properties": { "token": { "type": "string", "default": "hunter2" } }
            }),
            secret(),
        ),
    );

    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::SECRET_DEFAULT_NOT_EMPTY]);
    assert_eq!(result.errors[0].key, leaked.as_str());
    let declared = h.declared(&token).await;
    assert!(declared.has_secret_trait);
    assert_eq!(declared.data_classification, "secret");
    assert_eq!(declared.default_value, json!({}));
    assert!(h.stored(&leaked).await.is_none());
    let traits = h
        .validator
        .resolve_traits(token.as_str())
        .await
        .expect("resolves");
    assert!(traits.secret);
    assert_eq!(traits.raw["secret"], json!(true));
}

#[tokio::test]
async fn a_deleted_type_retires_its_setting_and_a_republished_one_revives_it() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let declared = h.declared(&timing()).await;

    h.delete(&timing(), timing_type("Default billing timing"));
    let retired = h.pass().await;

    assert_eq!(counts(&retired), (0, 0, 1, 0));
    assert!(retired.errors.is_empty(), "{:?}", retired.errors);
    assert_eq!(
        h.declared(&timing()).await.status,
        DeclarationStatus::Retired
    );
    assert_eq!(
        h.pass().await,
        ReconcileResult::default(),
        "already retired"
    );

    h.publish(&timing(), timing_type("Default billing timing"));
    let revived = h.pass().await;

    assert_eq!(counts(&revived), (0, 0, 0, 1));
    let again = h.declared(&timing()).await;
    assert_eq!(again.id, declared.id, "the row is revived, not re-minted");
    assert_eq!(again.status, DeclarationStatus::Active);
}

#[tokio::test]
async fn a_deleted_type_that_was_never_declared_is_nobodys_fault() {
    let h = Harness::new().await;
    h.delete(&timing(), timing_type("Default billing timing"));

    let result = h.pass().await;

    assert_eq!(result, ReconcileResult::default());
}

#[tokio::test]
async fn the_next_major_carries_the_values_across_and_the_old_type_is_left_alone() {
    // A gear ships the next major as a new type; the registry keeps the old
    // one. The old major is not reconciled beside its successor — it would be
    // refused as a regression on every pass.
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let first = h.declared(&timing()).await;
    let tenant = Uuid::new_v4();
    h.set_value(first.id, tenant, json!({ "timing": "arrears" }))
        .await;

    let second = key("cf.bss.pricing.default_timing.v2~");
    h.publish(
        &second,
        setting_type(
            &second,
            "Default billing timing",
            timing_value(&["advance", "arrears", "split"], "split"),
            local(),
        ),
    );
    let upgraded = h.pass().await;

    assert_eq!(upgraded.registered, 1);
    assert!(upgraded.errors.is_empty(), "{:?}", upgraded.errors);
    assert_eq!(
        h.declared(&timing()).await.status,
        DeclarationStatus::Retired
    );
    let successor = h.declared(&second).await;
    assert_eq!(successor.status, DeclarationStatus::Active);
    let conn = h.db.conn().expect("connection");
    let carried = ValueRepo
        .find_all(&conn, &AccessScope::allow_all(), successor.id)
        .await
        .expect("lookup");
    assert_eq!(carried.len(), 1);
    assert_eq!(carried[0].tenant_id, tenant);
    assert_eq!(carried[0].value, Some(json!({ "timing": "arrears" })));
    assert!(!carried[0].needs_review);

    assert_eq!(
        h.pass().await,
        ReconcileResult::default(),
        "both types are still published; the pass has converged"
    );
}

#[tokio::test]
async fn a_type_declared_key_is_refused_on_the_call_path() {
    // A call would have this service compose a type under an id its gear
    // publishes. The key says which way it is declared.
    let h = Harness::new().await;

    let result = h
        .client
        .register_declarations(
            &SecurityContext::anonymous(),
            "bss-pricing".to_owned(),
            vec![ContributedDeclaration::new(
                timing(),
                BOOL.to_owned(),
                json!(false),
                ScopeClass::Local,
            )],
        )
        .await
        .expect("the call answers");

    assert_eq!(codes(&result), [reason::DECLARED_BY_TYPE]);
    assert!(h.stored(&timing()).await.is_none());
    assert!(h.registrar.registered.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn an_unreachable_registry_fails_the_pass_and_declares_nothing() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.registry.inject(
        Fault::on(Call::List).fail(
            CanonicalError::service_unavailable()
                .with_detail("registry down")
                .create(),
        ),
    );

    let failed = PublishedSettingsPass::run(&h.client).await;

    assert!(
        matches!(failed, Err(CanonicalError::ServiceUnavailable { .. })),
        "{failed:?}"
    );
    assert!(h.stored(&timing()).await.is_none());
}

#[tokio::test]
async fn a_declaration_renders_with_the_traits_of_its_own_type() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let declared = h.declared(&timing()).await;
    let reads = crate::domain::declaration::DeclarationService::new(
        DeclarationRepo,
        crate::test_support::registry_client(),
    )
    .with_validator(Arc::clone(&h.validator));

    let rendered = reads.render_one(declared).await;

    assert_eq!(rendered.traits["scope_class"], json!("local"));
    assert_eq!(rendered.traits["mode"], json!("standard"));
}

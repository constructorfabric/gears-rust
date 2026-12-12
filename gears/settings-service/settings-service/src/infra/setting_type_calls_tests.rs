//! Settings declared by their own types, end to end over an in-memory
//! database: a gear hands its setting types to `register_settings`, and
//! the declarations, the values and the refusals are read back.
//!
//! No types registry stands behind the client here, and none is asked: a
//! setting type is resolved in this process, over this service's base and the
//! types this binary declares. Admission of such a type by the real registry,
//! which the gear's own publication goes through, is exercised in
//! `tests/gts_admission_test.rs`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::api::SettingsContributionClient;
use settings_service_sdk::gts::SETTING_TYPE_BASE_V2;
use settings_service_sdk::models::{ContributedDeclaration, ReconcileResult, ScopeClass};
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit_db::{DBProvider, DbError};
use toolkit_security::{AccessScope, SecurityContext};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::ContributionClient;
use crate::domain::category::{
    Category, CategoryDraft, CategoryKey, CategoryPatch, CategoryRepository, DomainVisibility,
};
use crate::domain::contribution::{ContributionService, reason};
use crate::domain::declaration::{Declaration, DeclarationRepository, DeclarationStatus};
use crate::domain::error::DomainError;
use crate::domain::validation::TypeValidator;
use crate::domain::value::ValueRepository;
use crate::field;
use crate::infra::setting_type_registration::SettingTypeRegistration;
use crate::infra::setting_types::SettingTypes;
use crate::infra::storage::category_repo::CategoryRepo;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::infra::storage::value_repo::ValueRepo;
use crate::infra::type_validator::GtsTypeValidator;
use crate::test_support::{
    FakeSource, RecordingAudit, RecordingPublisher, RecordingRegistrar, RecordingSecrets,
    registry_after_the_manifest, sqlite_provider,
};

const BOOL: &str = "gts.cf.core.settings.type_bool_flag.v1~";

/// The module the gear of these tests hands its types in under.
const OWNER: &str = "bss-pricing";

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

/// The client over a database and the setting types of one process, with the
/// categories it reads and writes through `categories`.
struct Wired<Cat> {
    client: ContributionClient<DeclarationRepo, Cat, ValueRepo, Arc<RecordingAudit>>,
    /// The Types Registry the client registers the types handed in with.
    registry: Arc<MockTypesRegistry>,
    validator: Arc<dyn TypeValidator>,
    audit: Arc<RecordingAudit>,
    registrar: Arc<RecordingRegistrar>,
    events: Arc<RecordingPublisher>,
    secrets: Arc<RecordingSecrets>,
}

impl<Cat: CategoryRepository + 'static> Wired<Cat> {
    fn over(db: Arc<DBProvider<DbError>>, types: Arc<SettingTypes>, categories: Cat) -> Self {
        let validator: Arc<dyn TypeValidator> = Arc::new(
            GtsTypeValidator::new(FakeSource::default().with_type(
                BOOL,
                json!({ "$id": format!("gts://{BOOL}"), "type": "boolean" }),
            ))
            .with_published_types(Arc::clone(&types) as _),
        );
        let audit = Arc::new(RecordingAudit::default());
        let registrar = Arc::new(RecordingRegistrar::default());
        // The store answers through a database connection of its own, as the
        // Credential Store of this process does: a read made from inside a
        // transaction is refused, as it is there.
        let secrets = Arc::new(RecordingSecrets::default());
        secrets.answer_through(Arc::clone(&db));
        let service = Arc::new(
            ContributionService::new(
                DeclarationRepo,
                categories,
                ValueRepo,
                Arc::clone(&validator),
                Arc::clone(&registrar)
                    as Arc<dyn crate::domain::contribution::SettingTypeRegistrar>,
                Arc::clone(&audit),
            )
            .with_secrets(Arc::clone(&secrets) as Arc<dyn crate::domain::ports::SecretManager>),
        );
        let events = Arc::new(RecordingPublisher::default());
        let registry = registry_after_the_manifest();
        let hub = Arc::new(ClientHub::new());
        registry.install(&hub);
        let client = ContributionClient::new(
            db,
            service,
            Arc::new(crate::domain::resolution::EffectiveCache::new(
                std::time::Duration::from_secs(30),
            )),
            Arc::clone(&events) as Arc<dyn crate::domain::ports::ChangePublisher>,
        )
        .with_setting_types(
            SettingTypeRegistration::new(Arc::clone(&hub), CancellationToken::new()),
            types,
        );
        Self {
            client,
            registry,
            validator,
            audit,
            registrar,
            events,
            secrets,
        }
    }
}

struct Harness {
    db: Arc<DBProvider<DbError>>,
    /// What this process checks the values of type-declared settings against.
    types: Arc<SettingTypes>,
    /// The setting types the gear ships, by key: what it hands in at a start.
    shipped: Mutex<BTreeMap<String, Value>>,
    client: ContributionClient<DeclarationRepo, CategoryRepo, ValueRepo, Arc<RecordingAudit>>,
    /// The Types Registry this process registers the types handed in with.
    registry: Arc<MockTypesRegistry>,
    validator: Arc<dyn TypeValidator>,
    audit: Arc<RecordingAudit>,
    registrar: Arc<RecordingRegistrar>,
    events: Arc<RecordingPublisher>,
    secrets: Arc<RecordingSecrets>,
}

impl Harness {
    /// A process over an empty database, whose gear ships nothing yet.
    async fn new() -> Self {
        Self::over(sqlite_provider().await)
    }

    /// Another process over `db`: it holds no type until its gear hands one
    /// in, as after a restart.
    fn over(db: Arc<DBProvider<DbError>>) -> Self {
        let types = Arc::new(SettingTypes::new());
        let wired = Wired::over(Arc::clone(&db), Arc::clone(&types), CategoryRepo);
        Self {
            db,
            types,
            shipped: Mutex::new(BTreeMap::new()),
            client: wired.client,
            registry: wired.registry,
            validator: wired.validator,
            audit: wired.audit,
            registrar: wired.registrar,
            events: wired.events,
            secrets: wired.secrets,
        }
    }

    /// A category as `POST /categories` writes it.
    async fn category(&self, key: &str, name: &str) {
        let conn = self.db.conn().expect("connection");
        CategoryRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                CategoryDraft {
                    key: CategoryKey::parse(key).expect("a category key"),
                    name: name.to_owned(),
                    description: None,
                    domain_affinity: None,
                    sort_order: 0,
                    icon: None,
                },
            )
            .await
            .expect("the category");
    }

    async fn category_at(&self, key: &str) -> Option<Category> {
        let conn = self.db.conn().expect("connection");
        CategoryRepo
            .find_by_key(
                &conn,
                &AccessScope::allow_all(),
                &CategoryKey::parse(key).expect("a category key"),
            )
            .await
            .expect("lookup")
    }

    /// The gear ships `content` as the type of `key` from now on.
    fn publish(&self, key: &SettingKey, content: Value) {
        self.shipped
            .lock()
            .expect("lock")
            .insert(key.to_string(), content);
    }

    /// The gear hands in every type it ships, as it does at a start.
    async fn pass(&self) -> ReconcileResult {
        let shipped = self
            .shipped
            .lock()
            .expect("lock")
            .values()
            .cloned()
            .collect();
        self.hand_in(OWNER, shipped).await
    }

    /// `owner` hands `types` in.
    async fn hand_in(&self, owner: &str, types: Vec<Value>) -> ReconcileResult {
        self.client
            .register_settings(&SecurityContext::anonymous(), owner.to_owned(), types)
            .await
            .expect("the call answers")
    }

    /// The owner retires the setting at `key`.
    async fn retire(&self, key: &SettingKey) -> ReconcileResult {
        self.client
            .retire_declarations(
                &SecurityContext::anonymous(),
                OWNER.to_owned(),
                vec![key.clone()],
            )
            .await
            .expect("the call answers")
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

    /// A credential a tenant set: the row holds the reference, the store the
    /// text, as a committed write of a secret leaves them.
    async fn set_secret(&self, declaration_id: Uuid, tenant_id: Uuid, reference: &str, text: &str) {
        self.secrets.seed(reference, text);
        self.hold_reference(declaration_id, tenant_id, reference)
            .await;
    }

    /// The row of a credential alone, whatever the store holds for it.
    async fn hold_reference(&self, declaration_id: Uuid, tenant_id: Uuid, reference: &str) {
        let conn = self.db.conn().expect("connection");
        ValueRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                crate::domain::value::ValueDraft {
                    declaration_id,
                    tenant_id,
                    value: None,
                    secret_ref: Some(reference.to_owned()),
                    data_classification: "secret".to_owned(),
                    needs_review: false,
                    needs_review_detail: None,
                    set_by: "an-admin".to_owned(),
                    set_by_tenant: None,
                },
            )
            .await
            .expect("value row");
    }

    async fn values_of(&self, declaration_id: Uuid) -> Vec<crate::domain::value::StoredValue> {
        let conn = self.db.conn().expect("connection");
        ValueRepo
            .find_all(&conn, &AccessScope::allow_all(), declaration_id)
            .await
            .expect("lookup")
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
async fn a_setting_type_handed_in_becomes_a_declaration() {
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
    assert_eq!(declared.owner_module.as_deref(), Some(OWNER));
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
    // The registrar composes a type for a setting whose declaration is
    // spelled out. Here the type is the gear's, which the gear publishes
    // itself: registering a document under its id would be this service
    // overwriting it.
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));

    h.pass().await;

    assert!(h.registrar.registered.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_call_that_hands_in_no_type_declares_nothing() {
    let h = Harness::new().await;

    let result = h.pass().await;

    assert_eq!(result, ReconcileResult::default());
}

#[tokio::test]
async fn the_same_types_handed_in_again_change_nothing() {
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
    // The wider type is a revision of the same major; the Schema Default is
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
async fn an_abstract_type_declares_nothing_and_costs_no_other_setting() {
    // A call refuses an abstract value type; a setting type its gear marks
    // abstract describes no value either, and takes none.
    let h = Harness::new().await;
    let base = key("cf.bss.pricing.any_timing.v1~");
    let mut any_timing = setting_type(&base, "Any timing", json!({ "type": "object" }), local());
    any_timing["x-gts-abstract"] = json!(true);
    h.publish(&base, any_timing);
    h.publish(&timing(), timing_type("Default billing timing"));

    let result = h.pass().await;

    assert_eq!(result.registered, 1);
    assert_eq!(codes(&result), [reason::NOT_A_VALUE_TYPE]);
    assert_eq!(result.errors[0].key, base.as_str());
    assert!(h.stored(&base).await.is_none());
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
    h.pass().await;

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
    h.pass().await;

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
    // The type makes no declaration, its default being a value like any
    // other; it is still what this process holds for the key.
    assert_eq!(codes(&h.pass().await), [reason::DEFAULT_INVALID]);

    let refused = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "arrears" }))
        .await
        .expect("validates");

    assert_eq!(refused.violations.len(), 1, "{:?}", refused.violations);
    assert_eq!(refused.violations[0].field, "value_type_id");
    assert_eq!(refused.violations[0].code, field::VALUE_TYPE_MALFORMED);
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
    h.pass().await;

    let refused = h
        .validator
        .validate_value(limits.as_str(), &json!({ "invoice": { "lines": 0 } }))
        .await
        .expect("validates");

    assert_eq!(refused.violations.len(), 1, "{:?}", refused.violations);
    assert_eq!(refused.violations[0].field, "value/invoice/lines");
}

#[tokio::test]
async fn a_key_no_type_was_handed_in_under_is_an_unknown_type() {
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
    h.pass().await;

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
async fn a_setting_its_owner_retired_is_revived_when_its_type_is_handed_in_again() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let declared = h.declared(&timing()).await;

    let retired = h.retire(&timing()).await;

    assert_eq!(counts(&retired), (0, 0, 1, 0));
    assert!(retired.errors.is_empty(), "{:?}", retired.errors);
    assert_eq!(
        h.declared(&timing()).await.status,
        DeclarationStatus::Retired
    );

    // The gear still ships the type, and its next start hands it in.
    let revived = h.pass().await;

    assert_eq!(counts(&revived), (0, 0, 0, 1));
    let again = h.declared(&timing()).await;
    assert_eq!(again.id, declared.id, "the row is revived, not re-minted");
    assert_eq!(again.status, DeclarationStatus::Active);
}

#[tokio::test]
async fn a_setting_whose_type_is_no_longer_shipped_is_retired_by_its_owner() {
    // A call says what its gear declares and nothing of what it declared
    // before, so a type left out of it retires nothing: the setting stays
    // declared until its owner retires it, by the key and under the module
    // the declaration is stored with.
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let declared = h.declared(&timing()).await;
    assert_eq!(declared.owner_module.as_deref(), Some(OWNER));

    // The next build ships no such document.
    let next = Harness::over(Arc::clone(&h.db));
    assert_eq!(next.pass().await, ReconcileResult::default());
    assert_eq!(
        next.declared(&timing()).await.status,
        DeclarationStatus::Active,
        "a type that is gone retires nothing"
    );
    // No gear of this process handed the type in, so no value of the setting
    // can be checked here, and none is taken.
    let unchecked = next
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "advance" }))
        .await
        .expect("validates");
    assert_eq!(unchecked.violations.len(), 1, "{:?}", unchecked.violations);
    assert_eq!(unchecked.violations[0].code, field::VALUE_TYPE_UNKNOWN);

    let anonymous = SecurityContext::anonymous();
    let retire = |owner: &str| {
        next.client
            .retire_declarations(&anonymous, owner.to_owned(), vec![timing()])
    };
    let by_another = retire("cf.other").await.expect("the call answers");
    assert_eq!(codes(&by_another), [reason::NOT_OWNER]);
    let by_owner = retire(OWNER).await.expect("the call answers");
    assert!(by_owner.errors.is_empty(), "{:?}", by_owner.errors);
    assert_eq!(by_owner.retired, 1);
    assert_eq!(
        next.declared(&timing()).await.status,
        DeclarationStatus::Retired
    );
    assert_eq!(
        next.pass().await,
        ReconcileResult::default(),
        "and stays so"
    );
}

/// A setting of one text, under `traits`, with no default: its Schema Default
/// is the empty object, which a secret setting takes too.
fn gateway_type(key: &SettingKey, traits: Value) -> Value {
    setting_type(
        key,
        "Gateway",
        json!({ "type": "object", "properties": { "token": { "type": "string" } } }),
        traits,
    )
}

#[tokio::test]
async fn a_type_that_turns_secret_at_the_same_major_is_refused_and_the_row_kept() {
    // The values a setting holds stay where they were put: inline for a
    // setting that is no secret, by reference for one that is. A type that
    // changes sides in place would leave the row saying one thing and the
    // stored values another, so it declares nothing — in either direction,
    // and with a default a secret setting may have.
    let secret = || json!({ "scope_class": "local", "data_classification": "secret" });
    for (first, second, stored_secret) in [(local(), secret(), false), (secret(), local(), true)] {
        let h = Harness::new().await;
        let gateway = key("cf.bss.pricing.gateway.v1~");
        h.publish(&gateway, gateway_type(&gateway, first));
        assert!(h.pass().await.errors.is_empty());
        let before = h.declared(&gateway).await;
        assert_eq!(before.has_secret_trait, stored_secret);

        h.publish(&gateway, gateway_type(&gateway, second));
        let result = h.pass().await;

        assert_eq!(codes(&result), [reason::SECRETNESS_CHANGED]);
        assert_eq!(counts(&result), (0, 0, 0, 0));
        let after = h.declared(&gateway).await;
        assert_eq!(after.has_secret_trait, stored_secret);
        assert_eq!(after.data_classification, before.data_classification);
        assert_eq!(
            after.updated_at, before.updated_at,
            "the row is not touched"
        );
    }
}

#[tokio::test]
async fn the_next_major_does_not_carry_values_across_the_secret_boundary() {
    // An upgrade copies each value as it is stored. Across the boundary that
    // would file plaintext under a secret setting, so the successor is not
    // declared and the predecessor stays the active major with its value.
    let h = Harness::new().await;
    let first = key("cf.bss.pricing.gateway.v1~");
    h.publish(&first, gateway_type(&first, local()));
    h.pass().await;
    let declared = h.declared(&first).await;
    let tenant = Uuid::new_v4();
    h.set_value(declared.id, tenant, json!({ "token": "not-yet-a-secret" }))
        .await;

    let second = key("cf.bss.pricing.gateway.v2~");
    h.publish(
        &second,
        gateway_type(
            &second,
            json!({ "scope_class": "local", "data_classification": "secret" }),
        ),
    );
    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::SECRETNESS_CHANGED]);
    assert_eq!(result.errors[0].key, second.as_str());
    assert!(h.stored(&second).await.is_none());
    assert_eq!(h.declared(&first).await.status, DeclarationStatus::Active);
    let conn = h.db.conn().expect("connection");
    let kept = ValueRepo
        .find_all(&conn, &AccessScope::allow_all(), declared.id)
        .await
        .expect("lookup");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].value, Some(json!({ "token": "not-yet-a-secret" })));
}

#[tokio::test]
async fn the_next_major_carries_the_values_across_and_the_old_type_is_left_alone() {
    // A gear ships the next major as a new type and goes on publishing the
    // old one, so it hands both in. The old major is not reconciled beside
    // its successor — it would be refused as a regression at every start.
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
        "both types are still handed in; the declarations have converged"
    );
    // The type of the old major is still held: a value of it, which a reader
    // of the retired key may yet be shown, is checked against its own type.
    let old = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "split" }))
        .await
        .expect("validates");
    assert_eq!(old.violations.len(), 1, "{:?}", old.violations);
    assert_eq!(old.violations[0].field, "value/timing");
}

#[tokio::test]
async fn a_document_that_is_no_setting_type_is_reported_to_its_gear_and_the_others_declared() {
    // A document without an id, one that is no setting type, and one whose
    // traits are outside the base's vocabulary: each is named in the answer
    // the gear gets, and the setting type beside them is declared.
    let h = Harness::new().await;
    let stray = key("cf.bss.pricing.stray_trait.v1~");

    let result = h
        .hand_in(
            OWNER,
            vec![
                json!({ "type": "object" }),
                json!({ "$id": "gts://gts.cf.bss.pricing.money.v1~", "type": "object" }),
                gateway_type(
                    &stray,
                    json!({ "scope_class": "local", "data_classification": "public", "colour": "red" }),
                ),
                timing_type("Default billing timing"),
            ],
        )
        .await;

    assert_eq!(counts(&result), (1, 0, 0, 0));
    let reported: Vec<(&str, &str)> = result
        .errors
        .iter()
        .map(|error| (error.key.as_str(), error.code.as_str()))
        .collect();
    assert_eq!(
        reported,
        [
            ("#0", reason::NOT_A_SETTING_TYPE),
            ("gts.cf.bss.pricing.money.v1~", reason::NOT_A_SETTING_TYPE),
            (stray.as_str(), reason::SETTING_TYPE_INVALID),
        ]
    );
    assert!(h.stored(&stray).await.is_none());
    assert_eq!(
        h.declared(&timing()).await.status,
        DeclarationStatus::Active
    );
}

#[tokio::test]
async fn a_key_another_module_declared_is_refused_and_its_values_keep_their_own_type() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let before = h.declared(&timing()).await;

    // Another gear hands in a type under the same key that takes any text.
    let loose = setting_type(
        &timing(),
        "Default billing timing",
        json!({
            "type": "object",
            "properties": { "timing": { "type": "string", "default": "advance" } }
        }),
        local(),
    );
    let result = h.hand_in("other-gear", vec![loose]).await;

    assert_eq!(codes(&result), [reason::NOT_OWNER]);
    assert_eq!(counts(&result), (0, 0, 0, 0));
    let after = h.declared(&timing()).await;
    assert_eq!(after.owner_module.as_deref(), Some(OWNER));
    assert_eq!(after.updated_at, before.updated_at, "nothing was written");
    // The values are still checked against the owner's type.
    let refused = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "whenever" }))
        .await
        .expect("validates");
    assert_eq!(refused.violations.len(), 1, "{:?}", refused.violations);
    assert_eq!(refused.violations[0].field, "value/timing");
}

fn gl() -> SettingKey {
    key("cf.bss.pricing.default_gl.v1~")
}

fn gl_type() -> Value {
    setting_type(
        &gl(),
        "Default GL code",
        json!({
            "type": "object",
            "properties": { "code": { "type": "string", "maxLength": 64 } },
            "additionalProperties": false
        }),
        local(),
    )
}

#[tokio::test]
async fn a_type_handed_in_reaches_the_types_registry_from_this_call_alone() {
    // The gear states its type in one place, the call: this service puts it
    // in the registry, as it was written, for whoever reads types.
    let h = Harness::new().await;
    let document = timing_type("Default billing timing");
    assert!(h.registry.content(timing().as_str()).is_none());

    h.publish(&timing(), document.clone());
    let result = h.pass().await;

    assert_eq!(codes(&result), [""; 0]);
    assert_eq!(h.registry.content(timing().as_str()), Some(document));
    // The next start hands the same type in: nothing is written anywhere.
    let submitted = h.registry.registered().len();
    assert_eq!(h.pass().await, ReconcileResult::default());
    assert_eq!(h.registry.registered().len(), submitted);
}

#[tokio::test]
async fn a_type_the_registry_refuses_is_not_declared_and_costs_no_other_its_declaration() {
    let h = Harness::new().await;
    h.registry.reject(
        timing().as_str(),
        types_registry_sdk::AdmissionFailureReason::InvalidSchema,
    );
    h.publish(&timing(), timing_type("Default billing timing"));
    h.publish(&gl(), gl_type());

    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::SETTING_TYPE_NOT_ADMITTED]);
    assert_eq!(result.errors[0].key, timing().to_string());
    assert_eq!(counts(&result), (1, 0, 0, 0));
    assert!(h.stored(&timing()).await.is_none());
    assert!(h.stored(&gl()).await.is_some());
    // A type the registry does not hold is not what a value is checked
    // against either.
    let checked = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "advance" }))
        .await
        .expect("validates");
    assert_eq!(checked.violations.len(), 1, "{:?}", checked.violations);
    assert_eq!(checked.violations[0].code, field::VALUE_TYPE_UNKNOWN);
}

#[tokio::test]
async fn a_revision_the_registry_refuses_leaves_the_setting_and_its_type_as_they_were() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let before = h.declared(&timing()).await;

    // The next build narrows the value, which the registry does not take as
    // a revision of the type it holds.
    h.registry.reject(
        timing().as_str(),
        types_registry_sdk::AdmissionFailureReason::IncompatibleWithBaseline,
    );
    h.publish(
        &timing(),
        setting_type(
            &timing(),
            "Default billing timing",
            timing_value(&["advance"], "advance"),
            local(),
        ),
    );
    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::SETTING_TYPE_NOT_ADMITTED]);
    assert_eq!(counts(&result), (0, 0, 0, 0));
    let after = h.declared(&timing()).await;
    assert_eq!(after.updated_at, before.updated_at, "nothing was written");
    // Values are still checked against the type the registry holds.
    let kept = h
        .validator
        .validate_value(timing().as_str(), &json!({ "timing": "arrears" }))
        .await
        .expect("validates");
    assert!(kept.is_accepted(), "{:?}", kept.violations);
}

#[tokio::test]
async fn a_document_that_makes_no_declaration_is_not_put_in_the_registry() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    let held = h.registry.content(timing().as_str());

    // Another module's document under the same key, and an abstract type.
    let foreign = h
        .hand_in("other-gear", vec![timing_type("Taken over")])
        .await;
    assert_eq!(codes(&foreign), [reason::NOT_OWNER]);
    let mut blueprint = gl_type();
    blueprint["x-gts-abstract"] = json!(true);
    let own = h.hand_in(OWNER, vec![blueprint]).await;
    assert_eq!(codes(&own), [reason::NOT_A_VALUE_TYPE]);

    assert_eq!(h.registry.content(timing().as_str()), held);
    assert!(h.registry.content(gl().as_str()).is_none());
}

#[tokio::test]
async fn a_registry_that_does_not_answer_fails_the_call_and_declares_nothing() {
    let h = Harness::new().await;
    h.registry.inject(
        types_registry_sdk::testing_platform::Fault::on(
            types_registry_sdk::testing_platform::Call::BatchGet,
        )
        .fail(toolkit_canonical_errors::CanonicalError::service_unavailable().create()),
    );

    let failed = h
        .client
        .register_settings(
            &SecurityContext::anonymous(),
            OWNER.to_owned(),
            vec![timing_type("Default billing timing")],
        )
        .await;

    assert!(failed.is_err(), "{failed:?}");
    assert!(h.stored(&timing()).await.is_none());
}

#[tokio::test]
async fn a_process_checks_no_value_until_the_owning_gear_hands_its_type_in() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;

    // A restart: the declaration is in the database, the type is not in the
    // process until the gear's init hands it in again.
    let restarted = Harness::over(Arc::clone(&h.db));
    let value = json!({ "timing": "arrears" });
    let early = restarted
        .validator
        .validate_value(timing().as_str(), &value)
        .await
        .expect("validates");
    assert_eq!(early.violations.len(), 1, "{:?}", early.violations);
    assert_eq!(early.violations[0].code, field::VALUE_TYPE_UNKNOWN);

    restarted.publish(&timing(), timing_type("Default billing timing"));
    assert_eq!(restarted.pass().await, ReconcileResult::default());

    let checked = restarted
        .validator
        .validate_value(timing().as_str(), &value)
        .await
        .expect("validates");
    assert!(checked.is_accepted(), "{:?}", checked.violations);
}

#[tokio::test]
async fn a_type_declared_key_is_refused_on_the_call_path() {
    // A spelled-out declaration would have this service compose a type under
    // an id its gear publishes. The key says which way it is declared.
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

/// The key of the same derived half under the base a call declares by.
fn call_key(derived: &str) -> SettingKey {
    use settings_service_sdk::gts::SETTING_TYPE_BASE;
    SettingKey::parse(&format!("{SETTING_TYPE_BASE}{derived}")).expect("a well-formed key")
}

impl Harness {
    /// A declaration handed over by a call, as a gear's own start makes it.
    async fn call(&self, owner: &str, key: SettingKey) -> ReconcileResult {
        self.client
            .register_declarations(
                &SecurityContext::anonymous(),
                owner.to_owned(),
                vec![ContributedDeclaration::new(
                    key,
                    BOOL.to_owned(),
                    json!(false),
                    ScopeClass::Local,
                )],
            )
            .await
            .expect("the call answers")
    }
}

#[tokio::test]
async fn a_name_a_call_declared_setting_holds_costs_the_type_its_own_setting_only() {
    // The same derived half under the other base is another setting, and a
    // category holds one active setting of a name. A gear that moves a
    // setting from a call to a type meets its own earlier declaration here:
    // the type is not declared, the call goes on, and the others are.
    let h = Harness::new().await;
    let held = call_key("cf.bss.pricing.default_timing.v1~");
    assert!(h.call("bss-pricing", held.clone()).await.errors.is_empty());
    let before = h.declared(&held).await;
    let gl = key("cf.bss.pricing.default_gl.v1~");
    h.publish(&timing(), timing_type("Default billing timing"));
    h.publish(&gl, gateway_type(&gl, local()));

    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::LEAF_NAME_TAKEN]);
    assert!(
        result.errors[0].message.contains(held.as_str()),
        "the holder is named: {}",
        result.errors[0].message
    );
    assert_eq!(counts(&result), (1, 0, 0, 0), "the other type is declared");
    assert!(h.stored(&timing()).await.is_none());
    assert_eq!(h.declared(&gl).await.status, DeclarationStatus::Active);
    let after = h.declared(&held).await;
    assert_eq!(after.status, DeclarationStatus::Active);
    assert_eq!(
        after.updated_at, before.updated_at,
        "the holder is untouched"
    );

    // The owner retires the spelled-out declaration, and the types handed in
    // again declare the setting.
    let retired = h
        .client
        .retire_declarations(
            &SecurityContext::anonymous(),
            "bss-pricing".to_owned(),
            vec![held.clone()],
        )
        .await
        .expect("the call answers");
    assert!(retired.errors.is_empty(), "{:?}", retired.errors);
    let result = h.pass().await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(
        h.declared(&timing()).await.status,
        DeclarationStatus::Active
    );
}

#[tokio::test]
async fn a_name_a_type_declared_setting_holds_is_refused_to_a_call_and_to_another_gear() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    assert!(h.pass().await.errors.is_empty());

    // The other way round: the call meets the type's declaration.
    let by_call = h
        .call("bss-pricing", call_key("cf.bss.pricing.default_timing.v1~"))
        .await;
    assert_eq!(codes(&by_call), [reason::LEAF_NAME_TAKEN]);
    assert!(
        h.stored(&call_key("cf.bss.pricing.default_timing.v1~"))
            .await
            .is_none()
    );

    // Another gear's type of the same name in the same category.
    let other = key("cf.other.pricing.default_timing.v1~");
    let result = h
        .hand_in("other-gear", vec![gateway_type(&other, local())])
        .await;
    assert_eq!(codes(&result), [reason::LEAF_NAME_TAKEN]);
    assert!(h.stored(&other).await.is_none());
    assert_eq!(
        h.declared(&timing()).await.status,
        DeclarationStatus::Active
    );
}

#[tokio::test]
async fn a_retired_setting_is_not_revived_into_a_name_taken_meanwhile() {
    let h = Harness::new().await;
    h.publish(&timing(), timing_type("Default billing timing"));
    h.pass().await;
    assert_eq!(h.retire(&timing()).await.retired, 1);
    let held = call_key("cf.bss.pricing.default_timing.v1~");
    assert!(h.call("bss-pricing", held.clone()).await.errors.is_empty());
    let retired = h.declared(&timing()).await;

    h.publish(&timing(), timing_type("A new title"));
    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::LEAF_NAME_TAKEN]);
    let after = h.declared(&timing()).await;
    assert_eq!(after.status, DeclarationStatus::Retired);
    assert_eq!(after.updated_at, retired.updated_at, "nothing was written");
    assert_eq!(h.declared(&held).await.status, DeclarationStatus::Active);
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

#[tokio::test]
async fn a_category_name_held_under_another_key_costs_the_type_its_own_setting_only() {
    // A category's key and its name are two things, and each is its own:
    // an administrator's `payments` may be named `pricing`. The category
    // a type's key names is then not there to be found by its key, and
    // cannot be created under its name. That is the store's refusal of one
    // write, not a failure of the call: the type is not declared, nothing
    // of it is left behind, and the others are.
    let h = Harness::new().await;
    h.category("payments", "pricing").await;
    let ledger = key("cf.bss.ledger.default_gl.v1~");
    h.publish(&timing(), timing_type("Default billing timing"));
    h.publish(&ledger, gateway_type(&ledger, local()));

    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::NAME_TAKEN]);
    assert_eq!(result.errors[0].key, timing().as_str());
    assert_eq!(counts(&result), (1, 0, 0, 0), "the other type is declared");
    assert!(h.stored(&timing()).await.is_none());
    assert!(
        h.category_at("pricing").await.is_none(),
        "the refused item leaves no category behind"
    );
    assert_eq!(h.declared(&ledger).await.status, DeclarationStatus::Active);
    assert_eq!(h.audit_count(), 1, "one record, of the declared setting");
}

/// The categories as a replica reads them a moment before another replica
/// commits: the first lookup by key finds nothing, whatever the store holds.
struct ReadBeforeTheOtherCommit {
    missed: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl CategoryRepository for ReadBeforeTheOtherCommit {
    async fn find<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<Category>, DomainError> {
        CategoryRepo.find(conn, scope, id).await
    }

    async fn find_by_key<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        key: &CategoryKey,
    ) -> Result<Option<Category>, DomainError> {
        if self.missed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            CategoryRepo.find_by_key(conn, scope, key).await
        } else {
            Ok(None)
        }
    }

    async fn insert<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        draft: CategoryDraft,
    ) -> Result<Category, DomainError> {
        CategoryRepo.insert(conn, scope, draft).await
    }

    async fn update<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
        patch: CategoryPatch,
        expected: time::OffsetDateTime,
    ) -> Result<Category, DomainError> {
        CategoryRepo.update(conn, scope, id, patch, expected).await
    }

    async fn delete<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
        expected: time::OffsetDateTime,
    ) -> Result<(), DomainError> {
        CategoryRepo.delete(conn, scope, id, expected).await
    }

    async fn list<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        visibility: &DomainVisibility,
        query: &toolkit_odata::ODataQuery,
    ) -> Result<crate::domain::odata::Listing<Category>, DomainError> {
        CategoryRepo.list(conn, scope, visibility, query).await
    }

    async fn count_referencing_declarations<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        id: Uuid,
    ) -> Result<u64, DomainError> {
        CategoryRepo.count_referencing_declarations(conn, id).await
    }
}

#[tokio::test]
async fn a_category_another_replica_created_first_is_read_again_and_is_no_refusal() {
    // Every replica of a release hands in the same types at its start. The one
    // that looked for the category before the other committed it creates
    // what is there by now, and the store refuses the write. That is no
    // error of the setting: the item is rolled back and read again, the
    // category the other replica created is found, and the setting declared.
    let h = Harness::new().await;
    let gl = key("cf.bss.pricing.default_gl.v1~");
    h.publish(&gl, gateway_type(&gl, local()));
    assert_eq!(counts(&h.pass().await), (1, 0, 0, 0), "the other replica");
    let created = h.category_at("pricing").await.expect("its category");
    h.publish(&timing(), timing_type("Default billing timing"));

    let missed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let late = Wired::over(
        Arc::clone(&h.db),
        Arc::clone(&h.types),
        ReadBeforeTheOtherCommit {
            missed: Arc::clone(&missed),
        },
    );
    let result = late
        .client
        .register_settings(
            &SecurityContext::anonymous(),
            OWNER.to_owned(),
            vec![timing_type("Default billing timing")],
        )
        .await
        .expect("the call answers");

    assert!(
        missed.load(std::sync::atomic::Ordering::SeqCst),
        "the late read was taken"
    );
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(counts(&result), (1, 0, 0, 0));
    let declared = h.declared(&timing()).await;
    assert_eq!(declared.status, DeclarationStatus::Active);
    assert_eq!(
        declared.category_id, created.id,
        "under the category the other replica created"
    );
    assert_eq!(
        late.audit.records.lock().expect("lock").len(),
        1,
        "the attempt that was rolled back left no record"
    );
}

/// A secret setting whose credential is one named text and nothing else.
fn credential_type(key: &SettingKey, field: &str) -> Value {
    setting_type(
        key,
        "Gateway",
        json!({
            "type": "object",
            "properties": { field: { "type": "string" } },
            "additionalProperties": false
        }),
        json!({ "scope_class": "local", "data_classification": "secret" }),
    )
}

#[tokio::test]
async fn the_next_major_of_a_secret_checks_each_credential_against_its_own_type() {
    // A credential is a typed value like any other, held elsewhere. The
    // next major renames its one field, so what a tenant stored under the
    // first no longer is one of its values. It is carried by reference all
    // the same, and held for review, where the resolver falls through it;
    // a credential the new type takes stays in use.
    let h = Harness::new().await;
    let first = key("cf.bss.pricing.gateway.v1~");
    h.publish(&first, credential_type(&first, "token"));
    assert!(h.pass().await.errors.is_empty());
    let predecessor = h.declared(&first).await;
    let (renamed, empty, lost) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    h.set_secret(
        predecessor.id,
        renamed,
        "ref-renamed",
        r#"{"token":"s3cr3t-text"}"#,
    )
    .await;
    h.set_secret(predecessor.id, empty, "ref-empty", "{}").await;
    h.hold_reference(predecessor.id, lost, "ref-lost").await;
    let audited = h.audit_count();

    let second = key("cf.bss.pricing.gateway.v2~");
    h.publish(&second, credential_type(&second, "credential"));
    let result = h.pass().await;

    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.registered, 1);
    assert_eq!(h.declared(&first).await.status, DeclarationStatus::Retired);
    let successor = h.declared(&second).await;
    let carried = h.values_of(successor.id).await;
    assert_eq!(carried.len(), 3);
    let of = |tenant: Uuid| {
        carried
            .iter()
            .find(|row| row.tenant_id == tenant)
            .expect("the tenant's row")
    };
    for (tenant, reference) in [
        (renamed, "ref-renamed"),
        (empty, "ref-empty"),
        (lost, "ref-lost"),
    ] {
        assert_eq!(of(tenant).secret_ref.as_deref(), Some(reference));
        assert_eq!(of(tenant).value, None, "a credential is never held inline");
    }
    assert!(of(renamed).needs_review, "the first major's shape");
    assert!(!of(empty).needs_review, "a credential both majors take");
    assert!(
        of(lost).needs_review,
        "nothing to check is nothing that fits"
    );
    for row in &carried {
        let detail = row.needs_review_detail.as_deref().unwrap_or_default();
        assert!(
            !detail.contains("s3cr3t-text") && !detail.contains("token"),
            "the detail says nothing of the credential: {detail}"
        );
    }
    assert_ne!(
        of(renamed).needs_review_detail,
        of(lost).needs_review_detail,
        "one did not fit, the other could not be read"
    );

    // One record per credential that was read, in its tenant, the value
    // masked; the one the store does not hold was not read.
    let reads: Vec<_> = h.audit.records()[audited..]
        .iter()
        .filter(|record| record.operation.as_str() == "secret_use")
        .cloned()
        .collect();
    let mut read_in: Vec<_> = reads.iter().map(|record| record.tenant_id).collect();
    read_in.sort();
    let mut expected = vec![Some(renamed), Some(empty)];
    expected.sort();
    assert_eq!(read_in, expected);
    for record in &reads {
        // Under the setting whose credential it is, which exists whatever
        // becomes of the upgrade.
        assert_eq!(record.declaration_key, first.as_str());
        assert!(matches!(
            record.post_image,
            Some(crate::audit::AuditValue::Masked)
        ));
        assert!(record.pre_image.is_none());
    }
    // A read is recorded outside the upgrade's transaction, so the record
    // stays when the upgrade is refused or rolled back; the records of the
    // upgrade itself go with its transaction.
    let records = h.audit.records();
    let in_transaction = h.audit.in_transaction.lock().expect("lock").clone();
    for (record, inside) in records[audited..].iter().zip(&in_transaction[audited..]) {
        assert_eq!(
            *inside,
            record.operation.as_str() != "secret_use",
            "{} of `{}`",
            record.operation.as_str(),
            record.declaration_key
        );
    }
}

#[tokio::test]
async fn a_credential_set_while_the_others_are_checked_is_checked_before_it_is_carried() {
    // The credentials are read before the upgrade's transaction. A tenant
    // sets one in the middle of those reads: the upgrade finds a row nobody
    // checked and writes nothing, and the item is read again, the new
    // credential with it. Nothing is left for the next start.
    let h = Harness::new().await;
    let first = key("cf.bss.pricing.gateway.v1~");
    h.publish(&first, credential_type(&first, "token"));
    assert!(h.pass().await.errors.is_empty());
    let predecessor = h.declared(&first).await;
    let (early, late) = (Uuid::new_v4(), Uuid::new_v4());
    h.set_secret(predecessor.id, early, "ref-early", r#"{"token":"a"}"#)
        .await;
    h.secrets.seed("ref-late", r#"{"token":"b"}"#);
    h.secrets
        .write_during_next_read(crate::domain::value::ValueDraft {
            declaration_id: predecessor.id,
            tenant_id: late,
            value: None,
            secret_ref: Some("ref-late".to_owned()),
            data_classification: "secret".to_owned(),
            needs_review: false,
            needs_review_detail: None,
            set_by: "an-admin".to_owned(),
            set_by_tenant: None,
        });
    let audited = h.audit_count();

    let second = key("cf.bss.pricing.gateway.v2~");
    h.publish(&second, credential_type(&second, "token"));
    let result = h.pass().await;

    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(h.declared(&first).await.status, DeclarationStatus::Retired);
    let carried = h.values_of(h.declared(&second).await.id).await;
    let mut references: Vec<_> = carried
        .iter()
        .map(|row| (row.secret_ref.clone(), row.needs_review))
        .collect();
    references.sort();
    assert_eq!(
        references,
        [
            (Some("ref-early".to_owned()), false),
            (Some("ref-late".to_owned()), false)
        ]
    );
    // One read the first time, both the second: each is recorded.
    let reads = h.audit.records()[audited..]
        .iter()
        .filter(|record| record.operation.as_str() == "secret_use")
        .count();
    assert_eq!(reads, 3);
}

#[tokio::test]
async fn the_next_major_of_a_secret_waits_for_a_store_that_cannot_answer() {
    // The credentials cannot be checked, so they are not carried: the
    // predecessor stays the active major with its values, the setting alone
    // is reported, and the next start upgrades it.
    let h = Harness::new().await;
    let first = key("cf.bss.pricing.gateway.v1~");
    h.publish(&first, credential_type(&first, "token"));
    assert!(h.pass().await.errors.is_empty());
    let predecessor = h.declared(&first).await;
    let tenant = Uuid::new_v4();
    h.set_secret(predecessor.id, tenant, "ref-1", r#"{"token":"t"}"#)
        .await;
    let second = key("cf.bss.pricing.gateway.v2~");
    h.publish(&second, credential_type(&second, "token"));
    h.publish(&timing(), timing_type("Default billing timing"));

    h.secrets.go_down();
    let result = h.pass().await;

    assert_eq!(codes(&result), [reason::SECRET_STORE_UNAVAILABLE]);
    assert_eq!(result.errors[0].key, second.as_str());
    assert_eq!(counts(&result), (1, 0, 0, 0), "the other type is declared");
    assert!(h.stored(&second).await.is_none());
    let kept = h.declared(&first).await;
    assert_eq!(kept.status, DeclarationStatus::Active);
    assert_eq!(kept.updated_at, predecessor.updated_at, "untouched");
    assert_eq!(h.values_of(predecessor.id).await.len(), 1);

    h.secrets
        .unavailable
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let result = h.pass().await;

    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(h.declared(&first).await.status, DeclarationStatus::Retired);
    let carried = h.values_of(h.declared(&second).await.id).await;
    assert_eq!(carried.len(), 1);
    assert!(!carried[0].needs_review);
    assert_eq!(carried[0].secret_ref.as_deref(), Some("ref-1"));
}

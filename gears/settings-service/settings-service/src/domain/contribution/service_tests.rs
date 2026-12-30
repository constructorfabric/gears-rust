//! The reconciler, run through the SDK contract over an in-memory database.
//!
//! Every test goes through `SettingsContributionClient` — the door a gear uses
//! from its init — so the per-item transactions, the real repositories and the
//! reconcile are exercised together, the way a boot exercises them.

use std::num::NonZeroU32;
use std::sync::Arc;

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::api::SettingsContributionClient;
use settings_service_sdk::gts::{SETTING_TYPE_BASE, setting_type_base_schema};
use settings_service_sdk::models::{
    ContributedClassification, ContributedDeclaration, ReconcileResult, ScopeClass, SettingMode,
};
use toolkit_db::{DbError, legacy::DBProvider};
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::{CredentialChecks, ItemError, Origin, Outcome, admit};
use crate::audit::AuditOperation;
use crate::domain::category::{CategoryKey, CategoryRepository};
use crate::domain::contribution::{ContributionService, reason};
use crate::domain::declaration::{Declaration, DeclarationRepository, DeclarationStatus};
use crate::domain::error::DomainError;
use crate::domain::value::ValueRepository;
use crate::infra::contribution_client::ContributionClient;
use crate::infra::storage::category_repo::CategoryRepo;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::infra::storage::value_repo::ValueRepo;
use crate::infra::type_validator::GtsTypeValidator;
use crate::test_support::{
    FakeSource, RecordingAudit, RecordingPublisher, RecordingRegistrar, sqlite_provider,
};

const BOOL: &str = "gts.cf.core.settings.type_bool_flag.v1~";
const PORT: &str = "gts.cf.core.settings.type_port.v1~";
const SECRET: &str = "gts.cf.core.settings.type_secret_string.v1~";
const NARROW_PORT: &str = "gts.cf.core.settings.type_narrow_port.v1~";
const STRING: &str = "gts.cf.core.settings.type_string.v1~";
const MODULE: &str = "settings-demo";
/// A setting some administrator already declared: a GTS type, not a value type.
const DECLARED_SETTING: &str =
    "gts.cf.core.settings.setting_type.v1~acme.settings.network.already_declared.v1~";

fn catalogue() -> FakeSource {
    FakeSource::default()
        .with_type(BOOL, json!({ "$id": format!("gts://{BOOL}"), "type": "boolean" }))
        .with_type(
            PORT,
            json!({ "$id": format!("gts://{PORT}"), "type": "integer", "minimum": 1, "maximum": 65535 }),
        )
        .with_type(
            SECRET,
            json!({
                "$id": format!("gts://{SECRET}"),
                "type": "string",
                "x-gts-traits": { "secret": true }
            }),
        )
        .with_type(STRING, json!({ "$id": format!("gts://{STRING}"), "type": "string" }))
        .with_type(
            NARROW_PORT,
            json!({ "$id": format!("gts://{NARROW_PORT}"), "type": "integer", "minimum": 1, "maximum": 10000 }),
        )
}

/// The same catalogue after the port type gained a narrower revision: the
/// upper bound moved, so a value stored under the old one may no longer pass.
fn narrowed_catalogue() -> FakeSource {
    FakeSource::default()
        .with_type(BOOL, json!({ "$id": format!("gts://{BOOL}"), "type": "boolean" }))
        .with_type(
            PORT,
            json!({ "$id": format!("gts://{PORT}"), "type": "integer", "minimum": 1, "maximum": 10000 }),
        )
        .with_type(STRING, json!({ "$id": format!("gts://{STRING}"), "type": "string" }))
}

struct Harness {
    db: Arc<DBProvider<DbError>>,
    client: ContributionClient<DeclarationRepo, CategoryRepo, ValueRepo, Arc<RecordingAudit>>,
    audit: Arc<RecordingAudit>,
    registrar: Arc<RecordingRegistrar>,
    published: Arc<RecordingPublisher>,
    secrets: Arc<crate::test_support::RecordingSecrets>,
}

impl Harness {
    async fn new() -> Self {
        Self::with_registrar(RecordingRegistrar::default()).await
    }

    /// A second client over the same database and a different catalogue: what
    /// a restart looks like once the types registry has moved on.
    fn with_catalogue(db: Arc<DBProvider<DbError>>, source: FakeSource) -> Self {
        Self::build(db, RecordingRegistrar::default(), source)
    }

    async fn with_registrar(registrar: RecordingRegistrar) -> Self {
        let db = sqlite_provider().await;
        Self::build(db, registrar, catalogue())
    }

    fn build(
        db: Arc<DBProvider<DbError>>,
        registrar: RecordingRegistrar,
        source: impl crate::infra::type_validator::SchemaSource + 'static,
    ) -> Self {
        let audit = Arc::new(RecordingAudit::default());
        let registrar = Arc::new(registrar);
        // The store answers through a database connection of its own, as the
        // Credential Store of this process does: a read made from inside a
        // transaction is refused, as it is there.
        let secrets = Arc::new(crate::test_support::RecordingSecrets::default());
        secrets.answer_through(Arc::clone(&db));
        let service = Arc::new(
            ContributionService::new(
                DeclarationRepo,
                CategoryRepo,
                ValueRepo,
                Arc::new(GtsTypeValidator::new(source)),
                Arc::clone(&registrar)
                    as Arc<dyn crate::domain::contribution::SettingTypeRegistrar>,
                Arc::clone(&audit),
            )
            .with_secrets(Arc::clone(&secrets) as Arc<dyn crate::domain::ports::SecretManager>),
        );
        let published = Arc::new(RecordingPublisher::default());
        let client = ContributionClient::new(
            Arc::clone(&db),
            service,
            Arc::new(crate::domain::resolution::EffectiveCache::new(
                std::time::Duration::from_secs(30),
            )),
            Arc::clone(&published) as Arc<dyn crate::domain::ports::ChangePublisher>,
        );
        Self {
            db,
            client,
            audit,
            registrar,
            published,
            secrets,
        }
    }

    /// A credential a tenant set: the row holds the reference, the store the
    /// text.
    async fn set_secret(&self, declaration_id: Uuid, tenant_id: Uuid, reference: &str, text: &str) {
        self.secrets.seed(reference, text);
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

    /// A harness whose passes end through the cache broadcast hook.
    async fn hooked(
        gateway: &Arc<crate::domain::coherence::testing::RecordingGateway>,
    ) -> (
        Self,
        Arc<crate::domain::coherence::testing::CountingMetrics>,
    ) {
        let (hook, metrics) = crate::domain::coherence::testing::publisher(gateway);
        let mut h = Self::new().await;
        h.client = h.client.with_coherence(hook);
        (h, metrics)
    }

    /// The keys announced as newly registered.
    fn registered_events(&self) -> Vec<String> {
        self.published
            .events
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|e| match e {
                crate::domain::ports::ValueEvent::DeclarationRegistered { key, .. } => {
                    Some(key.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The keys announced as changed in place.
    fn updated_events(&self) -> Vec<String> {
        self.published
            .events
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|e| match e {
                crate::domain::ports::ValueEvent::DeclarationUpdated { key, .. } => {
                    Some(key.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The keys announced as revived.
    fn reactivated_events(&self) -> Vec<String> {
        self.published
            .events
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|e| match e {
                crate::domain::ports::ValueEvent::DeclarationReactivated { key, .. } => {
                    Some(key.clone())
                }
                _ => None,
            })
            .collect()
    }

    async fn register(&self, declarations: Vec<ContributedDeclaration>) -> ReconcileResult {
        self.client
            .register_declarations(
                &SecurityContext::anonymous(),
                MODULE.to_owned(),
                declarations,
            )
            .await
            .expect("register succeeds")
    }

    async fn register_as(
        &self,
        module: &str,
        declarations: Vec<ContributedDeclaration>,
    ) -> ReconcileResult {
        self.client
            .register_declarations(
                &SecurityContext::anonymous(),
                module.to_owned(),
                declarations,
            )
            .await
            .expect("register succeeds")
    }

    async fn retire_as(&self, module: &str, keys: Vec<SettingKey>) -> ReconcileResult {
        self.client
            .retire_declarations(&SecurityContext::anonymous(), module.to_owned(), keys)
            .await
            .expect("retire succeeds")
    }

    async fn stored(&self, key: &SettingKey) -> Option<Declaration> {
        let conn = self.db.conn().expect("connection");
        DeclarationRepo
            .find_by_key(&conn, &AccessScope::allow_all(), key.as_str())
            .await
            .expect("lookup")
    }

    /// Store a value the way an administrator's write leaves it.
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

    /// Every stored row of one declaration.
    async fn values_of(&self, declaration_id: Uuid) -> Vec<crate::domain::value::StoredValue> {
        let conn = self.db.conn().expect("connection");
        ValueRepo
            .find_all(&conn, &AccessScope::allow_all(), declaration_id)
            .await
            .expect("lookup")
    }

    async fn category_exists(&self, slug: &str) -> bool {
        let conn = self.db.conn().expect("connection");
        CategoryRepo
            .find_by_key(
                &conn,
                &AccessScope::allow_all(),
                &CategoryKey::parse(slug).expect("slug"),
            )
            .await
            .expect("lookup")
            .is_some()
    }
}

fn key(category: &str, name: &str, major: u32) -> SettingKey {
    SettingKey::contributed(
        "cf",
        "settings_demo",
        category,
        name,
        NonZeroU32::new(major).expect("non-zero major"),
    )
    .expect("well-formed key")
}

fn flag(category: &str, name: &str) -> ContributedDeclaration {
    ContributedDeclaration::new(
        key(category, name, 1),
        BOOL.to_owned(),
        json!(false),
        ScopeClass::Cascading,
    )
}

fn port(name: &str, default: Value) -> ContributedDeclaration {
    ContributedDeclaration::new(
        key("network", name, 1),
        PORT.to_owned(),
        default,
        ScopeClass::Global,
    )
}

fn codes(result: &ReconcileResult) -> Vec<&str> {
    result.errors.iter().map(|e| e.code.as_str()).collect()
}

#[tokio::test]
async fn a_fresh_set_registers_every_declaration_and_its_categories() {
    let h = Harness::new().await;
    let result = h
        .register(vec![
            flag("network", "proxy_enabled"),
            port("listen_port", json!(8080)),
            flag("limits", "strict"),
        ])
        .await;

    assert_eq!(
        (
            result.registered,
            result.updated,
            result.retired,
            result.reactivated
        ),
        (3, 0, 0, 0)
    );
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    // Categories are vivified from the key's third segment, once each.
    assert!(h.category_exists("network").await);
    assert!(h.category_exists("limits").await);
    // The type is registered before the row exists, once per declaration.
    let registered = h.registrar.registered.lock().expect("lock").clone();
    assert_eq!(registered.len(), 3);
    assert!(
        registered
            .iter()
            .any(|(k, t)| k == key("network", "listen_port", 1).as_str() && t == PORT)
    );
    // One event per registered row.
    assert_eq!(h.registered_events().len(), 3);
    let stored = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    assert_eq!(stored.source, "module_contributed");
    assert_eq!(stored.owner_module.as_deref(), Some(MODULE));
    assert_eq!(stored.status, DeclarationStatus::Active);
    assert_eq!(stored.data_classification, "public");
    assert!(!stored.has_secret_trait);
    assert!(
        stored.requires_step_up,
        "step-up is the default until the caller opts out"
    );
}

#[tokio::test]
async fn a_second_boot_with_the_same_set_changes_nothing() {
    // Idempotence is the whole point of a reconcile: a restart converges.
    let h = Harness::new().await;
    let set = vec![
        flag("network", "proxy_enabled"),
        port("listen_port", json!(8080)),
    ];
    h.register(set.clone()).await;
    let before = h.stored(&key("network", "listen_port", 1)).await;
    let announced = h.registered_events().len();

    let result = h.register(set).await;

    assert_eq!(
        (
            result.registered,
            result.updated,
            result.retired,
            result.reactivated
        ),
        (0, 0, 0, 0)
    );
    assert!(result.errors.is_empty());
    assert_eq!(h.stored(&key("network", "listen_port", 1)).await, before);
    assert_eq!(
        h.registered_events().len(),
        announced,
        "no event for a boot that changed nothing"
    );
}

#[tokio::test]
async fn changed_metadata_is_updated_in_place() {
    let h = Harness::new().await;
    h.register(vec![flag("network", "proxy_enabled")]).await;

    let mut changed = flag("network", "proxy_enabled");
    changed.description = Some("Route egress through the proxy".to_owned());
    changed.mode = Some(SettingMode::Advanced);
    changed.requires_step_up = Some(false);
    let result = h.register(vec![changed]).await;

    assert_eq!(result.updated, 1);
    let stored = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    assert_eq!(
        stored.description.as_deref(),
        Some("Route egress through the proxy")
    );
    assert_eq!(stored.mode, "advanced");
    assert!(!stored.requires_step_up);
    // The reconcile is the only path that can move these gates — the
    // administrative edit refuses a contributed row — and it runs unattended,
    // so the event is the whole of the trail. Losing it would make the change
    // observable nowhere.
    assert!(
        h.updated_events()
            .contains(&key("network", "proxy_enabled", 1).to_string()),
        "an in-place metadata change announces itself"
    );
}

#[tokio::test]
async fn a_retype_at_the_same_major_is_refused_and_the_row_kept() {
    let h = Harness::new().await;
    h.register(vec![flag("network", "proxy_enabled")]).await;

    let mut retyped = flag("network", "proxy_enabled");
    retyped.value_type_id = STRING.to_owned();
    retyped.default_value = json!("off");
    let result = h.register(vec![retyped]).await;

    assert_eq!(codes(&result), vec![reason::VALUE_TYPE_CHANGED]);
    assert_eq!(
        result.errors[0].key,
        key("network", "proxy_enabled", 1).to_string()
    );
    let stored = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    assert_eq!(stored.value_type_id, BOOL);
    assert_eq!(stored.default_value, json!(false));
}

#[tokio::test]
async fn a_changed_default_or_scope_class_at_the_same_major_is_refused() {
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;

    let result = h.register(vec![port("listen_port", json!(9090))]).await;
    assert_eq!(codes(&result), vec![reason::BEHAVIOR_AFFECTING_CHANGE]);

    let mut rescoped = port("listen_port", json!(8080));
    rescoped.scope_class = ScopeClass::Local;
    let result = h.register(vec![rescoped]).await;
    assert_eq!(codes(&result), vec![reason::BEHAVIOR_AFFECTING_CHANGE]);

    let stored = h
        .stored(&key("network", "listen_port", 1))
        .await
        .expect("row");
    assert_eq!(
        (stored.default_value, stored.scope_class.as_str()),
        (json!(8080), "global")
    );
}

#[tokio::test]
async fn an_invalid_default_is_refused_with_field_detail() {
    let h = Harness::new().await;
    let result = h.register(vec![port("listen_port", json!(70000))]).await;

    assert_eq!(codes(&result), vec![reason::DEFAULT_INVALID]);
    assert!(
        result.errors[0].message.contains("value"),
        "{}",
        result.errors[0].message
    );
    assert!(h.stored(&key("network", "listen_port", 1)).await.is_none());
    assert!(
        !h.category_exists("network").await,
        "a refused item vivifies nothing"
    );
}

#[tokio::test]
async fn an_unknown_value_type_is_refused() {
    let h = Harness::new().await;
    let unknown = ContributedDeclaration::new(
        key("network", "mystery", 1),
        "gts.cf.core.settings.type_nope.v1~".to_owned(),
        json!(1),
        ScopeClass::Global,
    );
    let result = h.register(vec![unknown]).await;
    assert_eq!(codes(&result), vec![reason::VALUE_TYPE_UNKNOWN]);
}

/// The registry of [`catalogue`] with what the real one also holds: the
/// abstract setting base and one declared setting.
fn catalogue_with_setting_types() -> FakeSource {
    let declared = SettingKey::parse(DECLARED_SETTING).expect("a setting key");
    catalogue()
        .with_type(SETTING_TYPE_BASE, setting_type_base_schema())
        .with_derived_type(
            DECLARED_SETTING,
            crate::infra::setting_type_registrar::setting_type_schema(&declared, BOOL),
        )
}

#[tokio::test]
async fn a_setting_or_the_abstract_base_as_the_value_type_refuses_that_item_only() {
    let h = Harness::build(
        sqlite_provider().await,
        RecordingRegistrar::default(),
        catalogue_with_setting_types(),
    );
    let declare = |name: &str, value_type: &str, default: Value| {
        ContributedDeclaration::new(
            key("network", name, 1),
            value_type.to_owned(),
            default,
            ScopeClass::Cascading,
        )
    };
    let result = h
        .register(vec![
            declare("as_setting", DECLARED_SETTING, json!(true)),
            declare("as_base", SETTING_TYPE_BASE, json!({ "payload": true })),
            flag("network", "proxy_enabled"),
        ])
        .await;
    assert_eq!(
        codes(&result),
        vec![reason::NOT_A_VALUE_TYPE, reason::NOT_A_VALUE_TYPE],
        "{result:?}"
    );
    assert_eq!(result.registered, 1, "the rest of the set is reconciled");
    let registered = h.registrar.registered.lock().expect("lock").clone();
    assert_eq!(
        registered,
        vec![(
            key("network", "proxy_enabled", 1).to_string(),
            BOOL.to_owned()
        )],
        "no setting type registered for a refused item"
    );
    for name in ["as_setting", "as_base"] {
        assert!(
            h.stored(&key("network", name, 1)).await.is_none(),
            "`{name}` left no row"
        );
    }
}

#[tokio::test]
async fn a_value_type_id_that_is_no_type_id_refuses_that_item_only() {
    // Over the adapter the gear reads the registry through, which answers such
    // an id as an absent type: the item is refused as naming an unknown type, and
    // the set is not failed as if the registry were down.
    let h = Harness::build(
        sqlite_provider().await,
        RecordingRegistrar::default(),
        crate::test_support::registry_types(),
    );
    let [word, instance] = crate::test_support::NOT_TYPE_IDS;
    let declare = |name: &str, value_type: &str| {
        ContributedDeclaration::new(
            key("network", name, 1),
            value_type.to_owned(),
            json!(true),
            ScopeClass::Cascading,
        )
    };
    let result = h
        .register(vec![
            declare("as_word", word),
            declare("as_instance", instance),
            flag("network", "proxy_enabled"),
        ])
        .await;
    assert_eq!(
        codes(&result),
        vec![reason::VALUE_TYPE_UNKNOWN, reason::VALUE_TYPE_UNKNOWN],
        "{result:?}"
    );
    assert_eq!(result.registered, 1, "the rest of the set is reconciled");
    for name in ["as_word", "as_instance"] {
        assert!(
            h.stored(&key("network", name, 1)).await.is_none(),
            "`{name}` left no row"
        );
    }
}

#[tokio::test]
async fn a_value_type_whose_schema_does_not_build_refuses_that_item_only() {
    use crate::test_support::{UNBUILDABLE_TYPE, unbuildable_type_schema};
    let h = Harness::build(
        sqlite_provider().await,
        RecordingRegistrar::default(),
        catalogue().with_type(UNBUILDABLE_TYPE, unbuildable_type_schema("(")),
    );
    let unbuildable = ContributedDeclaration::new(
        key("network", "wrapped", 1),
        UNBUILDABLE_TYPE.to_owned(),
        json!({ "inner": "3" }),
        ScopeClass::Cascading,
    );
    let result = h
        .register(vec![unbuildable, flag("network", "proxy_enabled")])
        .await;
    assert_eq!(
        codes(&result),
        vec![reason::VALUE_TYPE_UNSUPPORTED],
        "{result:?}"
    );
    assert_eq!(result.registered, 1, "the rest of the set is reconciled");
    assert!(h.stored(&key("network", "wrapped", 1)).await.is_none());
}

#[tokio::test]
async fn an_unreachable_registry_fails_the_registration_and_refuses_nothing() {
    // The value-type check answers two ways: a refusal of the type, which
    // refuses the one item, and a failure of the lookup, which is not a
    // verdict on any type. A registry that cannot be reached is the second:
    // the call fails as unavailable, and nothing is reported refused or kept.
    let h = Harness::build(
        sqlite_provider().await,
        RecordingRegistrar::default(),
        FakeSource {
            unavailable: true,
            ..catalogue()
        },
    );

    let err = h
        .client
        .register_declarations(
            &SecurityContext::anonymous(),
            MODULE.to_owned(),
            vec![flag("network", "proxy_enabled")],
        )
        .await
        .expect_err("an unreachable registry is a failure, not a refusal");

    assert!(
        matches!(
            err,
            toolkit_canonical_errors::CanonicalError::ServiceUnavailable { .. }
        ),
        "{err:?}"
    );
    assert!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .is_none(),
        "no declaration was stored"
    );
    assert!(!h.category_exists("network").await);
    assert!(h.registrar.registered.lock().expect("lock").is_empty());
    assert!(h.registered_events().is_empty());
}

#[tokio::test]
async fn a_stored_row_with_a_non_value_type_is_not_reconciled_or_reactivated() {
    // A row the module owns that names the abstract base — written before
    // the check existed — re-registered as it is: active it is refused and
    // left alone, retired it is refused and stays retired.
    let h = Harness::build(
        sqlite_provider().await,
        RecordingRegistrar::default(),
        catalogue_with_setting_types(),
    );
    // The category comes from an ordinary registration; the row itself is
    // written straight to the store.
    h.register(vec![flag("network", "proxy_enabled")]).await;
    let category_id = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("registered")
        .category_id;
    let key = key("network", "as_base", 1);
    {
        let conn = h.db.conn().expect("connection");
        DeclarationRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                crate::domain::declaration::DeclarationDraft {
                    key: key.to_string(),
                    leaf_slug: key.leaf_slug().to_owned(),
                    value_type_id: SETTING_TYPE_BASE.to_owned(),
                    category_id,
                    default_value: json!({ "payload": true }),
                    scope_class: "cascading".to_owned(),
                    mode: "standard".to_owned(),
                    requires_step_up: true,
                    anonymous_exposable: false,
                    domain_affinity: None,
                    has_secret_trait: false,
                    data_classification: "public".to_owned(),
                    source: "module_contributed".to_owned(),
                    owner_module: Some(MODULE.to_owned()),
                    licence_feature: None,
                    display_name: None,
                    description: None,
                    created_by: MODULE.to_owned(),
                },
            )
            .await
            .expect("stored");
    }
    let contributed = ContributedDeclaration::new(
        key.clone(),
        SETTING_TYPE_BASE.to_owned(),
        json!({ "payload": true }),
        ScopeClass::Cascading,
    );

    let result = h.register(vec![contributed.clone()]).await;
    assert_eq!(codes(&result), vec![reason::NOT_A_VALUE_TYPE], "{result:?}");

    assert_eq!(h.retire_as(MODULE, vec![key.clone()]).await.retired, 1);
    let result = h.register(vec![contributed]).await;
    assert_eq!(codes(&result), vec![reason::NOT_A_VALUE_TYPE], "{result:?}");
    assert_eq!(result.reactivated, 0);
    let row = h.stored(&key).await.expect("the row is kept");
    assert_eq!(row.status, DeclarationStatus::Retired);
}

#[tokio::test]
async fn a_secret_type_is_classified_secret_and_takes_only_an_empty_default() {
    let h = Harness::new().await;
    let mut token = ContributedDeclaration::new(
        key("security", "api_token", 1),
        SECRET.to_owned(),
        json!(""),
        ScopeClass::Cascading,
    );
    token.data_classification = Some(ContributedClassification::Public);
    let result = h.register(vec![token]).await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let stored = h
        .stored(&key("security", "api_token", 1))
        .await
        .expect("row");
    assert_eq!(
        stored.data_classification, "secret",
        "secret comes from the trait, never the caller"
    );
    assert!(stored.has_secret_trait);

    let leaked = ContributedDeclaration::new(
        key("security", "other_token", 1),
        SECRET.to_owned(),
        json!("hunter2"),
        ScopeClass::Cascading,
    );
    let result = h.register(vec![leaked]).await;
    assert_eq!(codes(&result), vec![reason::SECRET_DEFAULT_NOT_EMPTY]);

    let mut conflicted = ContributedDeclaration::new(
        key("security", "third_token", 1),
        SECRET.to_owned(),
        json!(""),
        ScopeClass::Cascading,
    );
    conflicted.data_classification = Some(ContributedClassification::Pii);
    let result = h.register(vec![conflicted]).await;
    assert_eq!(codes(&result), vec![reason::CLASSIFICATION_CONFLICT]);
}

#[tokio::test]
async fn a_sensitive_setting_cannot_be_anonymous_exposable() {
    let h = Harness::new().await;
    let mut email = ContributedDeclaration::new(
        key("notifications", "support_email", 1),
        STRING.to_owned(),
        json!(""),
        ScopeClass::Global,
    );
    email.data_classification = Some(ContributedClassification::Pii);
    email.anonymous_exposable = Some(true);
    let result = h.register(vec![email]).await;
    assert_eq!(codes(&result), vec![reason::EXPOSABLE_NOT_SENSITIVE]);

    let mut banner = ContributedDeclaration::new(
        key("notifications", "banner", 1),
        STRING.to_owned(),
        json!(""),
        ScopeClass::Global,
    );
    banner.anonymous_exposable = Some(true);
    let result = h.register(vec![banner]).await;
    assert!(result.errors.is_empty());
    assert!(
        h.stored(&key("notifications", "banner", 1))
            .await
            .expect("row")
            .anonymous_exposable
    );
}

#[tokio::test]
async fn one_refused_item_does_not_block_the_rest() {
    let h = Harness::new().await;
    let result = h
        .register(vec![
            flag("network", "proxy_enabled"),
            port("listen_port", json!(0)),
            flag("limits", "strict"),
        ])
        .await;

    assert_eq!(result.registered, 2);
    assert_eq!(codes(&result), vec![reason::DEFAULT_INVALID]);
    assert!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .is_some()
    );
    assert!(h.stored(&key("limits", "strict", 1)).await.is_some());
    assert!(h.stored(&key("network", "listen_port", 1)).await.is_none());
}

#[tokio::test]
async fn retire_then_re_register_revives_the_same_row() {
    let h = Harness::new().await;
    h.register(vec![flag("network", "proxy_enabled")]).await;
    let original = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");

    let result = h
        .retire_as(MODULE, vec![key("network", "proxy_enabled", 1)])
        .await;
    assert_eq!(result.retired, 1);
    assert_eq!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .expect("row")
            .status,
        DeclarationStatus::Retired
    );

    // Retiring again counts nothing and is not an error.
    let result = h
        .retire_as(MODULE, vec![key("network", "proxy_enabled", 1)])
        .await;
    assert_eq!((result.retired, result.errors.len()), (0, 0));

    let result = h.register(vec![flag("network", "proxy_enabled")]).await;
    assert_eq!(result.reactivated, 1);
    let revived = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    assert_eq!(revived.id, original.id, "revived in place, not re-minted");
    assert_eq!(revived.status, DeclarationStatus::Active);
    assert!(
        h.reactivated_events()
            .contains(&key("network", "proxy_enabled", 1).to_string()),
        "the revival is announced as an event"
    );
    // Type registration happened once: the retirement left the type in place.
    assert_eq!(h.registrar.registered.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn retire_refuses_unknown_keys_and_other_modules_keys() {
    let h = Harness::new().await;
    h.register(vec![flag("network", "proxy_enabled")]).await;

    let result = h
        .retire_as(
            "someone-else",
            vec![
                key("network", "proxy_enabled", 1),
                key("network", "ghost", 1),
            ],
        )
        .await;

    assert_eq!(result.retired, 0);
    assert_eq!(codes(&result), vec![reason::NOT_OWNER, reason::NOT_FOUND]);
    assert_eq!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .expect("row")
            .status,
        DeclarationStatus::Active
    );
}

#[tokio::test]
async fn another_module_cannot_take_over_a_key() {
    let h = Harness::new().await;
    h.register(vec![flag("network", "proxy_enabled")]).await;

    let mut theirs = flag("network", "proxy_enabled");
    theirs.description = Some("mine now".to_owned());
    let result = h.register_as("someone-else", vec![theirs]).await;

    assert_eq!(codes(&result), vec![reason::NOT_OWNER]);
    assert_eq!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .expect("row")
            .description,
        None
    );
}

#[tokio::test]
async fn a_lower_major_than_the_active_one_is_always_refused() {
    let h = Harness::new().await;
    let v3 = ContributedDeclaration::new(
        key("limits", "quota", 3),
        PORT.to_owned(),
        json!(10),
        ScopeClass::Global,
    );
    h.register(vec![v3]).await;
    let v1 = ContributedDeclaration::new(
        key("limits", "quota", 1),
        PORT.to_owned(),
        json!(10),
        ScopeClass::Global,
    );
    let result = h.register(vec![v1]).await;
    assert_eq!(codes(&result), vec![reason::MAJOR_REGRESSION]);
}

#[tokio::test]
async fn re_registering_a_retired_lower_major_beside_an_active_higher_one_is_a_regression() {
    // A rollback or a stale binary sends the v1 the gear upgraded from. Its
    // row exists, retired; reviving it beside the live v2 would break the one
    // active major a path may hold. It is refused for that item alone, as a
    // lower major never registered is, and the rest of the batch proceeds.
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let v2 = ContributedDeclaration::new(
        key("network", "listen_port", 2),
        NARROW_PORT.to_owned(),
        json!(8080),
        ScopeClass::Global,
    );
    h.register(vec![v2]).await;

    let result = h
        .register(vec![
            port("listen_port", json!(8080)),
            flag("network", "proxy_enabled"),
        ])
        .await;
    assert_eq!(codes(&result), vec![reason::MAJOR_REGRESSION]);
    assert_eq!(result.registered, 1, "the rest of the batch went through");
    assert_eq!(
        h.stored(&key("network", "listen_port", 1))
            .await
            .expect("v1")
            .status,
        DeclarationStatus::Retired
    );
    assert_eq!(
        h.stored(&key("network", "listen_port", 2))
            .await
            .expect("v2")
            .status,
        DeclarationStatus::Active
    );
}

#[tokio::test]
async fn a_retired_lower_major_stays_retired_when_the_higher_one_is_retired_too() {
    // The same rule whatever the status of the higher major: a gear does not
    // roll a setting back by re-registering an older major. Only the highest
    // major a path has used comes back by being registered again.
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let v2 = ContributedDeclaration::new(
        key("network", "listen_port", 2),
        NARROW_PORT.to_owned(),
        json!(8080),
        ScopeClass::Global,
    );
    h.register(vec![v2.clone()]).await;
    h.retire_as(MODULE, vec![key("network", "listen_port", 2)])
        .await;

    let result = h.register(vec![port("listen_port", json!(8080))]).await;
    assert_eq!(codes(&result), vec![reason::MAJOR_REGRESSION]);
    assert_eq!(
        h.stored(&key("network", "listen_port", 1))
            .await
            .expect("v1")
            .status,
        DeclarationStatus::Retired
    );
    // The highest major is the one that comes back.
    let result = h.register(vec![v2]).await;
    assert_eq!(result.errors, Vec::new());
    assert_eq!(result.reactivated, 1);
}

#[tokio::test]
async fn a_higher_major_carries_every_value_across_and_retires_the_predecessor() {
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let v1 = key("network", "listen_port", 1);
    let predecessor = h.stored(&v1).await.expect("v1");

    // Two administrator-set values, one of which the successor's type refuses.
    let tenant_ok = Uuid::new_v4();
    let tenant_bad = Uuid::new_v4();
    h.set_value(predecessor.id, tenant_ok, json!(9090)).await;
    h.set_value(predecessor.id, tenant_bad, json!(70000)).await;

    // v2 narrows the type: a port becomes a bounded one the second value fails.
    let v2 = ContributedDeclaration::new(
        key("network", "listen_port", 2),
        NARROW_PORT.to_owned(),
        json!(8080),
        ScopeClass::Global,
    );
    let result = h.register(vec![v2]).await;
    assert_eq!(result.errors, Vec::new());
    assert_eq!(result.registered, 1);

    // Exactly one major on the path is active.
    let successor = h
        .stored(&key("network", "listen_port", 2))
        .await
        .expect("v2");
    assert_eq!(successor.status, DeclarationStatus::Active);
    assert_eq!(
        h.stored(&v1).await.expect("v1").status,
        DeclarationStatus::Retired
    );

    // Every value carried across at the same scope; the failing one flagged
    // with its detail rather than coerced or dropped.
    let carried = h.values_of(successor.id).await;
    assert_eq!(carried.len(), 2);
    let ok = carried
        .iter()
        .find(|r| r.tenant_id == tenant_ok)
        .expect("the valid one");
    assert_eq!(ok.value, Some(json!(9090)));
    assert!(!ok.needs_review);
    let bad = carried
        .iter()
        .find(|r| r.tenant_id == tenant_bad)
        .expect("the failing one");
    assert_eq!(bad.value, Some(json!(70000)), "never coerced");
    assert!(bad.needs_review);
    assert!(bad.needs_review_detail.is_some());

    // The predecessor keeps its own rows; nothing was moved out from under it.
    assert_eq!(h.values_of(predecessor.id).await.len(), 2);

    // Both keys evicted and both events published.
    let events = h.published.events.lock().expect("lock");
    let registered = events.iter().any(|e| {
        matches!(e, crate::domain::ports::ValueEvent::DeclarationRegistered { key, .. }
            if key == successor.key.as_str())
    });
    let retired = events.iter().any(|e| {
        matches!(e, crate::domain::ports::ValueEvent::DeclarationRetired { key, .. }
            if key == v1.as_str())
    });
    assert!(registered && retired, "{events:?}");
}

#[tokio::test]
async fn a_higher_major_over_an_all_retired_path_is_an_ordinary_registration() {
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let v1 = key("network", "listen_port", 1);
    h.retire_as(MODULE, vec![v1.clone()]).await;

    let v2 = ContributedDeclaration::new(
        key("network", "listen_port", 2),
        PORT.to_owned(),
        json!(8080),
        ScopeClass::Global,
    );
    let result = h.register(vec![v2]).await;
    assert_eq!(result.errors, Vec::new());
    assert_eq!(result.registered, 1);
    assert_eq!(
        h.stored(&v1).await.expect("v1").status,
        DeclarationStatus::Retired
    );
    assert_eq!(
        h.stored(&key("network", "listen_port", 2))
            .await
            .expect("v2")
            .status,
        DeclarationStatus::Active
    );
}

#[tokio::test]
async fn reactivating_re_validates_the_retained_values_against_the_type() {
    // The type gains a narrower revision while the setting sits retired: what
    // no longer validates comes back flagged, not served and not discarded.
    let h = Harness::with_registrar(RecordingRegistrar::default()).await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let key_v1 = key("network", "listen_port", 1);
    let stored = h.stored(&key_v1).await.expect("v1");
    let tenant_ok = Uuid::new_v4();
    let tenant_bad = Uuid::new_v4();
    h.set_value(stored.id, tenant_ok, json!(9090)).await;
    h.set_value(stored.id, tenant_bad, json!(70000)).await;
    h.retire_as(MODULE, vec![key_v1.clone()]).await;

    // Re-registered at the same major, but the catalogue now refuses the second
    // value. A fresh harness carries the narrowed catalogue and the same rows.
    let narrowed = Harness::with_catalogue(Arc::clone(&h.db), narrowed_catalogue());
    let result = narrowed
        .register(vec![ContributedDeclaration::new(
            key_v1.clone(),
            PORT.to_owned(),
            json!(8080),
            ScopeClass::Global,
        )])
        .await;
    assert_eq!(result.errors, Vec::new());
    assert_eq!(result.reactivated, 1);
    assert_eq!(
        narrowed.stored(&key_v1).await.expect("v1").status,
        DeclarationStatus::Active
    );

    let rows = narrowed.values_of(stored.id).await;
    let ok = rows
        .iter()
        .find(|r| r.tenant_id == tenant_ok)
        .expect("the valid one");
    assert!(!ok.needs_review);
    let bad = rows
        .iter()
        .find(|r| r.tenant_id == tenant_bad)
        .expect("the failing one");
    assert!(bad.needs_review);
    assert!(bad.needs_review_detail.is_some());
    assert_eq!(bad.value, Some(json!(70000)), "never coerced");

    let events = narrowed.published.events.lock().expect("lock");
    assert!(
        events.iter().any(|e| matches!(
            e,
            crate::domain::ports::ValueEvent::DeclarationReactivated { .. }
        )),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_registration_and_a_retirement_publish_their_events() {
    let h = Harness::new().await;
    h.register(vec![flag("network", "proxy_enabled")]).await;
    let k = key("network", "proxy_enabled", 1);
    h.retire_as(MODULE, vec![k.clone()]).await;
    let events = h.published.events.lock().expect("lock");
    let registered = events.iter().any(|e| {
        matches!(e, crate::domain::ports::ValueEvent::DeclarationRegistered { key, .. }
            if key == k.as_str())
    });
    let retired = events.iter().any(|e| {
        matches!(e, crate::domain::ports::ValueEvent::DeclarationRetired { key, .. }
            if key == k.as_str())
    });
    assert!(registered && retired, "{events:?}");
}

#[tokio::test]
async fn a_registry_failure_rolls_the_item_back() {
    let h = Harness::with_registrar(RecordingRegistrar {
        fail: true,
        ..RecordingRegistrar::default()
    })
    .await;

    let err = h
        .client
        .register_declarations(
            &SecurityContext::anonymous(),
            MODULE.to_owned(),
            vec![flag("network", "proxy_enabled")],
        )
        .await
        .expect_err("an unreachable registry is a failure, not a refusal");

    assert!(
        matches!(
            err,
            toolkit_canonical_errors::CanonicalError::ServiceUnavailable { .. }
        ),
        "{err:?}"
    );
    assert!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .is_none()
    );
    // The category was vivified in the same transaction, so it is gone too.
    assert!(!h.category_exists("network").await);
    assert!(h.registered_events().is_empty());
}

/// A key of vendor `acme`, whose settings a test's registry admits or not.
fn acme_key(category: &str, name: &str, major: u32) -> SettingKey {
    SettingKey::contributed(
        "acme",
        "settings_demo",
        category,
        name,
        NonZeroU32::new(major).expect("non-zero major"),
    )
    .expect("well-formed key")
}

#[tokio::test]
async fn a_vendor_the_registry_does_not_admit_costs_its_declaration_alone() {
    let h = Harness::new().await;
    *h.registrar.not_admitted.lock().expect("lock") = Some("acme");
    let refused = acme_key("limits", "strict", 1);

    let result = h
        .register(vec![
            ContributedDeclaration::new(
                refused.clone(),
                BOOL.to_owned(),
                json!(false),
                ScopeClass::Cascading,
            ),
            flag("network", "proxy_enabled"),
        ])
        .await;

    assert_eq!(codes(&result), vec![reason::VENDOR_NOT_ADMITTED]);
    assert_eq!(result.errors[0].key, refused.to_string());
    assert_eq!(result.registered, 1, "the next declaration is still taken");
    assert!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .is_some()
    );
    // The refused one left nothing, the category made for it included.
    assert!(h.stored(&refused).await.is_none());
    assert!(!h.category_exists("limits").await);
    assert_eq!(h.registered_events().len(), 1, "only the next one");
}

#[tokio::test]
async fn an_upgrade_the_registry_does_not_admit_keeps_its_predecessor_in_force() {
    // The type of the successor is registered after the predecessor was
    // retired in the same transaction: a refusal that committed would leave
    // the setting with no active major at all.
    let h = Harness::new().await;
    let v1 = acme_key("network", "proxy", 1);
    let v2 = acme_key("network", "proxy", 2);
    let declared = |key: &SettingKey| {
        ContributedDeclaration::new(
            key.clone(),
            BOOL.to_owned(),
            json!(false),
            ScopeClass::Cascading,
        )
    };
    h.register(vec![declared(&v1)]).await;
    let predecessor = h.stored(&v1).await.expect("v1");
    let tenant = Uuid::new_v4();
    h.set_value(predecessor.id, tenant, json!(true)).await;
    let events_before = h.published.events.lock().expect("lock").len();
    *h.registrar.not_admitted.lock().expect("lock") = Some("acme");

    let result = h
        .register(vec![declared(&v2), flag("limits", "strict")])
        .await;

    assert_eq!(codes(&result), vec![reason::VENDOR_NOT_ADMITTED]);
    assert_eq!(result.registered, 1, "the next declaration is still taken");
    let kept = h.stored(&v1).await.expect("v1 is still there");
    assert_eq!(kept.id, predecessor.id);
    assert_eq!(kept.status, DeclarationStatus::Active);
    assert_eq!(h.values_of(predecessor.id).await.len(), 1);
    assert!(h.stored(&v2).await.is_none(), "no successor row");
    assert_eq!(
        h.published.events.lock().expect("lock").len(),
        events_before + 1,
        "announced: the next declaration, and nothing of the refused upgrade"
    );
}

#[tokio::test]
async fn a_contribution_records_every_changed_row_and_no_unchanged_one() {
    // The trail is what makes an unattended reconcile accountable: a gear that
    // rewrites a platform's declarations on upgrade must leave a mark. A boot
    // that changes nothing must not, or the trail becomes one entry per restart
    // and stops being readable.
    let h = Harness::new().await;
    let set = vec![
        flag("network", "proxy_enabled"),
        port("listen_port", json!(8080)),
    ];

    h.register(set.clone()).await;
    assert_eq!(
        h.audit.operations(),
        vec!["create"; 2],
        "one record per registered row"
    );

    h.register(set).await;
    assert_eq!(
        h.audit.operations(),
        vec!["create"; 2],
        "a boot that converges writes nothing"
    );
}

#[tokio::test]
async fn contribution_records_carry_no_tenant() {
    // The whole point of the scopeless record: a declaration sits at no scope,
    // so the reconcile never asks the Tenant Resolver for one. That lookup,
    // made from inside this transaction, is what stopped hosts from booting.
    let h = Harness::new().await;
    h.register(vec![flag("network", "proxy_enabled")]).await;

    let records = h.audit.records();
    assert!(!records.is_empty(), "the registration was recorded");
    assert!(
        records.iter().all(|r| r.tenant_id.is_none()),
        "a declaration record borrows no scope"
    );
}

#[tokio::test]
async fn a_loosened_gate_leaves_a_record_naming_both_sides() {
    // PRD 5.7: clearing `requires_step_up` must be audited. The reconcile is
    // the only path that can move it on a contributed declaration, so this
    // record is the only trace the change has.
    let h = Harness::new().await;
    h.register(vec![flag("network", "proxy_enabled")]).await;

    let mut loosened = flag("network", "proxy_enabled");
    loosened.requires_step_up = Some(false);
    h.register(vec![loosened]).await;

    let records = h.audit.records();
    let change = records
        .iter()
        .rfind(|r| r.operation == AuditOperation::Change)
        .expect("the loosening was recorded");
    let pre = format!("{:?}", change.pre_image);
    let post = format!("{:?}", change.post_image);
    assert!(
        pre.contains("requires_step_up") && post.contains("requires_step_up"),
        "both images name the gate that moved"
    );
    assert!(change.tenant_id.is_none(), "still no borrowed scope");
}

#[tokio::test]
async fn a_type_whose_secret_trait_is_misspelt_is_refused_not_classified_public() {
    // The registry resolves the type; its `x-gts-traits` says `"secret": "true"`,
    // a string. Read as absent, the setting would be declared public and its
    // values stored in clear. It must be refused with nothing written.
    const MISSPELT: &str = "gts.cf.core.settings.type_misspelt_secret.v1~";
    let source = catalogue().with_type(
        MISSPELT,
        json!({
            "$id": format!("gts://{MISSPELT}"),
            "type": "string",
            "x-gts-traits": { "secret": "true" }
        }),
    );
    let h = Harness::build(
        sqlite_provider().await,
        RecordingRegistrar::default(),
        source,
    );
    let token = ContributedDeclaration::new(
        key("security", "misspelt_token", 1),
        MISSPELT.to_owned(),
        json!(""),
        ScopeClass::Cascading,
    );

    let result = h.register(vec![token]).await;

    assert_eq!(codes(&result), vec![reason::VALUE_TYPE_UNKNOWN]);
    assert!(
        result.errors[0].message.contains("malformed trait"),
        "{:?}",
        result.errors
    );
    assert!(
        h.stored(&key("security", "misspelt_token", 1))
            .await
            .is_none(),
        "nothing is written for a type this service cannot classify"
    );
}

#[tokio::test]
async fn another_module_cannot_take_over_a_path_by_shipping_a_higher_major() {
    // The upgrade retires the predecessor and registers the successor under
    // the caller's name. Without an ownership check, any co-located module
    // could retire another module's live declaration by naming its path at a
    // higher major, as the same-major update and the retire path already
    // forbid.
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let v1 = key("network", "listen_port", 1);
    let predecessor = h.stored(&v1).await.expect("v1");
    let tenant = Uuid::new_v4();
    h.set_value(predecessor.id, tenant, json!(9090)).await;

    let theirs = ContributedDeclaration::new(
        key("network", "listen_port", 2),
        NARROW_PORT.to_owned(),
        json!(8080),
        ScopeClass::Global,
    );
    let result = h.register_as("someone-else", vec![theirs]).await;

    assert_eq!(codes(&result), vec![reason::NOT_OWNER]);
    assert_eq!(result.registered, 0);
    assert!(
        result.errors[0].message.contains("owned by another module"),
        "{:?}",
        result.errors
    );
    // The predecessor is untouched: still active, still owned, its value in place.
    let still = h.stored(&v1).await.expect("v1");
    assert_eq!(still.status, DeclarationStatus::Active);
    assert_eq!(still.owner_module.as_deref(), Some(MODULE));
    assert_eq!(h.values_of(predecessor.id).await.len(), 1);
    assert!(
        h.stored(&key("network", "listen_port", 2)).await.is_none(),
        "no successor was minted"
    );
    let events = h.published.events.lock().expect("lock");
    assert!(
        !events.iter().any(|e| matches!(
            e,
            crate::domain::ports::ValueEvent::DeclarationRetired { .. }
        )),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_key_whose_category_segment_is_not_a_category_key_is_refused_and_nothing_is_created() {
    // GTS admits a 129-character token; the category grammar stops at 128.
    // The gate refuses the key as not namespaced — and before anything comes
    // into being: no row, no category, no type registration, no event.
    let h = Harness::new().await;
    let too_long = "a".repeat(129);
    let key = SettingKey::contributed(
        "cf",
        "settings_demo",
        &too_long,
        "flag",
        NonZeroU32::new(1).expect("non-zero major"),
    )
    .expect("GTS admits the token");

    let result = h
        .register(vec![ContributedDeclaration::new(
            key.clone(),
            BOOL.to_owned(),
            json!(false),
            ScopeClass::Cascading,
        )])
        .await;

    assert_eq!(codes(&result), vec![reason::KEY_NOT_NAMESPACED]);
    assert_eq!(result.registered, 0);
    assert!(h.stored(&key).await.is_none(), "no declaration row");
    // No category either — by construction: the repository takes a
    // `CategoryKey`, and this slug is not one.
    assert!(CategoryKey::parse(&too_long).is_err());
    assert!(
        h.registrar.registered.lock().expect("lock").is_empty(),
        "the type was never registered"
    );
    assert!(h.registered_events().is_empty(), "nothing was announced");
}

#[tokio::test]
async fn an_upgrade_that_fails_at_its_last_step_leaves_the_predecessor_active_and_untouched() {
    // The upgrade retires the predecessor, inserts the successor, copies every
    // value, and records the retirement last. Failing that last step is the
    // hardest case for the atomicity promise: everything else has already run
    // inside the transaction, and all of it has to come undone.
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let v1 = key("network", "listen_port", 1);
    let predecessor = h.stored(&v1).await.expect("v1");
    let tenant_one = Uuid::new_v4();
    let tenant_two = Uuid::new_v4();
    h.set_value(predecessor.id, tenant_one, json!(9090)).await;
    h.set_value(predecessor.id, tenant_two, json!(9091)).await;
    let events_before = h.published.events.lock().expect("lock").len();

    // The record about the predecessor's retirement is the one refused.
    *h.audit.fail_on_key.lock().expect("lock") = Some(v1.to_string());
    let v2 = key("network", "listen_port", 2);
    let err = h
        .client
        .register_declarations(
            &SecurityContext::anonymous(),
            MODULE.to_owned(),
            vec![ContributedDeclaration::new(
                v2.clone(),
                NARROW_PORT.to_owned(),
                json!(8080),
                ScopeClass::Global,
            )],
        )
        .await
        .expect_err("a store that cannot take the record fails the upgrade");
    assert!(
        matches!(
            err,
            toolkit_canonical_errors::CanonicalError::ServiceUnavailable { .. }
        ),
        "{err:?}"
    );

    // The predecessor: active, its two values where they were.
    let kept = h.stored(&v1).await.expect("v1 is still there");
    assert_eq!(kept.status, DeclarationStatus::Active);
    assert_eq!(kept.id, predecessor.id);
    let values = h.values_of(predecessor.id).await;
    assert_eq!(values.len(), 2);
    assert!(values.iter().all(|r| !r.needs_review));
    // The successor: never came to be, values and all.
    assert!(h.stored(&v2).await.is_none(), "no successor row");
    // Nothing announced: neither the registration nor the retirement.
    assert_eq!(
        h.published.events.lock().expect("lock").len(),
        events_before,
        "no event for a transaction that rolled back"
    );
}

#[tokio::test]
async fn a_secret_placeholder_must_be_an_instance_of_the_type_on_contribution_too() {
    // The same rule as the admin path: empty, and a value of the type. An empty
    // array for a string-shaped secret is empty but refused by the schema.
    let h = Harness::new().await;
    let result = h
        .register(vec![ContributedDeclaration::new(
            key("security", "array_token", 1),
            SECRET.to_owned(),
            json!([]),
            ScopeClass::Cascading,
        )])
        .await;
    assert_eq!(codes(&result), vec![reason::DEFAULT_INVALID]);
}

// ── Registration precedes the row ────────────────────────────────────────────

/// One log both the registrar and the declaration repository write to, so the
/// order of the two calls is observed rather than inferred.
type Journal = Arc<std::sync::Mutex<Vec<String>>>;

struct JournalingRegistrar(Journal);

#[async_trait::async_trait]
impl crate::domain::contribution::SettingTypeRegistrar for JournalingRegistrar {
    async fn register_setting_type(
        &self,
        key: &SettingKey,
        _value_type_id: &str,
    ) -> Result<(), crate::domain::error::DomainError> {
        self.0.lock().expect("lock").push(format!("register {key}"));
        Ok(())
    }
}

/// The real repository, logging each insert. Armed, it retires a row just
/// before that row is locked, once: what another transaction leaves when it
/// commits between a read of the path and the lock.
struct JournalingDeclarations {
    journal: Journal,
    retire_before_lock: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl DeclarationRepository for JournalingDeclarations {
    async fn visible_keys<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        visibility: &crate::domain::category::visibility::DomainVisibility,
        hidden_for: &[Uuid],
        keys: &[String],
    ) -> Result<Vec<String>, crate::domain::error::DomainError> {
        DeclarationRepo
            .visible_keys(conn, scope, visibility, hidden_for, keys)
            .await
    }
    async fn list_candidates<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        visibility: &crate::domain::category::visibility::DomainVisibility,
        hidden_for: &[Uuid],
        flagged_at: Option<Uuid>,
        query: &toolkit_odata::ODataQuery,
        narrowing: &crate::domain::declaration::BrowseNarrowing<'_>,
    ) -> Result<
        toolkit_odata::Page<crate::domain::declaration::BrowseCandidate>,
        crate::domain::error::DomainError,
    > {
        DeclarationRepo
            .list_candidates(
                conn, scope, visibility, hidden_for, flagged_at, query, narrowing,
            )
            .await
    }
    async fn find_by_key<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        key: &str,
    ) -> Result<Option<Declaration>, crate::domain::error::DomainError> {
        DeclarationRepo.find_by_key(conn, scope, key).await
    }
    async fn find_by_key_prefix<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        key_prefix: &str,
    ) -> Result<Vec<Declaration>, crate::domain::error::DomainError> {
        DeclarationRepo
            .find_by_key_prefix(conn, scope, key_prefix)
            .await
    }
    async fn insert<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        draft: crate::domain::declaration::DeclarationDraft,
    ) -> Result<Declaration, crate::domain::error::DomainError> {
        self.journal
            .lock()
            .expect("lock")
            .push(format!("insert {}", draft.key));
        DeclarationRepo.insert(conn, scope, draft).await
    }
    async fn update_metadata<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
        metadata: crate::domain::declaration::DeclarationMetadata,
        expected: Option<time::OffsetDateTime>,
        redefines: bool,
    ) -> Result<(), crate::domain::error::DomainError> {
        DeclarationRepo
            .update_metadata(conn, scope, id, metadata, expected, redefines)
            .await
    }
    async fn set_status<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
        status: DeclarationStatus,
        expected: Option<time::OffsetDateTime>,
    ) -> Result<(), crate::domain::error::DomainError> {
        DeclarationRepo
            .set_status(conn, scope, id, status, expected)
            .await
    }
    async fn find_locked<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<Declaration>, crate::domain::error::DomainError> {
        DeclarationRepo.find_locked(conn, scope, id).await
    }
    async fn lock_for_update<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<(), crate::domain::error::DomainError> {
        if self
            .retire_before_lock
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            DeclarationRepo
                .set_status(conn, scope, id, DeclarationStatus::Retired, None)
                .await?;
        }
        DeclarationRepo.lock_for_update(conn, scope, id).await
    }
    async fn delete<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
        expected: time::OffsetDateTime,
    ) -> Result<(), crate::domain::error::DomainError> {
        DeclarationRepo.delete(conn, scope, id, expected).await
    }
    async fn set_default<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
        default_value: &Value,
    ) -> Result<(), crate::domain::error::DomainError> {
        DeclarationRepo
            .set_default(conn, scope, id, default_value)
            .await
    }
    async fn find<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        visibility: &crate::domain::category::visibility::DomainVisibility,
        id: Uuid,
    ) -> Result<Option<Declaration>, crate::domain::error::DomainError> {
        DeclarationRepo.find(conn, scope, visibility, id).await
    }
    async fn find_by_category<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        category_id: Uuid,
    ) -> Result<Vec<Declaration>, crate::domain::error::DomainError> {
        DeclarationRepo
            .find_by_category(conn, scope, category_id)
            .await
    }
    async fn find_by_ids<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        ids: &[Uuid],
    ) -> Result<Vec<Declaration>, crate::domain::error::DomainError> {
        DeclarationRepo.find_by_ids(conn, scope, ids).await
    }
    async fn list<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        visibility: &crate::domain::category::visibility::DomainVisibility,
        hidden_for: &[Uuid],
        flagged_at: Option<Uuid>,
        query: &toolkit_odata::ODataQuery,
    ) -> Result<crate::domain::odata::Listing<Declaration>, crate::domain::error::DomainError> {
        DeclarationRepo
            .list(conn, scope, visibility, hidden_for, flagged_at, query)
            .await
    }
    async fn tally_by_category<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        visibility: &crate::domain::category::visibility::DomainVisibility,
        hidden_for: &[Uuid],
        category_ids: &[Uuid],
    ) -> Result<
        std::collections::HashMap<Uuid, crate::domain::declaration::CategoryTally>,
        crate::domain::error::DomainError,
    > {
        DeclarationRepo
            .tally_by_category(conn, scope, visibility, hidden_for, category_ids)
            .await
    }
    async fn count_by_source_status<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
    ) -> Result<std::collections::HashMap<(String, String), u64>, crate::domain::error::DomainError>
    {
        DeclarationRepo.count_by_source_status(conn, scope).await
    }
}

#[tokio::test]
async fn each_setting_type_is_registered_before_its_row_is_written() {
    // The order is the guarantee: a type registered whose insert then fails is
    // harmless and reused by the retry, while a row written before its type
    // would name a type the registry does not have.
    let journal: Journal = Arc::default();
    let db = sqlite_provider().await;
    let service = Arc::new(ContributionService::new(
        JournalingDeclarations {
            journal: Arc::clone(&journal),
            retire_before_lock: Arc::default(),
        },
        CategoryRepo,
        ValueRepo,
        Arc::new(GtsTypeValidator::new(catalogue())),
        Arc::new(JournalingRegistrar(Arc::clone(&journal)))
            as Arc<dyn crate::domain::contribution::SettingTypeRegistrar>,
        Arc::new(RecordingAudit::default()),
    ));
    let client = ContributionClient::new(
        Arc::clone(&db),
        service,
        Arc::new(crate::domain::resolution::EffectiveCache::new(
            std::time::Duration::from_secs(30),
        )),
        Arc::new(RecordingPublisher::default()) as Arc<dyn crate::domain::ports::ChangePublisher>,
    );
    let result = client
        .register_declarations(
            &SecurityContext::anonymous(),
            MODULE.to_owned(),
            vec![flag("network", "proxy_enabled"), flag("limits", "strict")],
        )
        .await
        .expect("register succeeds");
    assert_eq!(result.registered, 2, "{result:?}");

    let first = key("network", "proxy_enabled", 1).to_string();
    let second = key("limits", "strict", 1).to_string();
    assert_eq!(
        *journal.lock().expect("lock"),
        vec![
            format!("register {first}"),
            format!("insert {first}"),
            format!("register {second}"),
            format!("insert {second}"),
        ]
    );
}

// ── Value types a module registers itself ────────────────────────────────────

#[tokio::test]
async fn a_module_declares_settings_of_a_value_type_it_registered_itself() {
    // The catalogue is what this gear ships, not the only shapes there are: a
    // module may register its own value type, in its own namespace and with the
    // gear's trait vocabulary, and its settings validate against it like any
    // catalogue type's — including a secret trait deciding how values are kept.
    const RETRY: &str = "gts.acme.demo.values.retry_policy.v1~";
    const TOKEN: &str = "gts.acme.demo.values.api_token.v1~";
    let source = catalogue()
        .with_type(
            RETRY,
            json!({
                "$id": format!("gts://{RETRY}"),
                "type": "object",
                "properties": { "attempts": { "type": "integer", "minimum": 1 } },
                "required": ["attempts"],
                "additionalProperties": false
            }),
        )
        .with_type(
            TOKEN,
            json!({
                "$id": format!("gts://{TOKEN}"),
                "type": "string",
                "x-gts-traits": { "secret": true }
            }),
        );
    let h = Harness::build(
        sqlite_provider().await,
        RecordingRegistrar::default(),
        source,
    );
    let declare = |name: &str, value_type: &str, default: Value| {
        ContributedDeclaration::new(
            key("network", name, 1),
            value_type.to_owned(),
            default,
            ScopeClass::Cascading,
        )
    };
    let result = h
        .register(vec![
            declare("retry", RETRY, json!({ "attempts": 3 })),
            declare("backoff", RETRY, json!({ "attempts": 0 })),
            declare("token", TOKEN, json!("")),
        ])
        .await;
    assert_eq!(result.registered, 2, "{result:?}");
    assert_eq!(
        codes(&result),
        vec![reason::DEFAULT_INVALID],
        "its own schema refuses"
    );

    let conn = h.db.conn().expect("connection");
    let token = DeclarationRepo
        .find_by_key(
            &conn,
            &AccessScope::allow_all(),
            key("network", "token", 1).as_str(),
        )
        .await
        .expect("lookup")
        .expect("registered");
    assert!(
        token.has_secret_trait,
        "the module type's secret trait is honoured"
    );
    assert_eq!(token.data_classification, "secret");
}

// ── The display name ─────────────────────────────────────────────────────────

/// A flag as `flag` builds it, carrying the label a console shows.
fn labelled_flag(category: &str, name: &str, display_name: &str) -> ContributedDeclaration {
    let mut declaration = flag(category, name);
    declaration.display_name = Some(display_name.to_owned());
    declaration
}

#[tokio::test]
async fn a_contributed_display_name_is_stored_with_the_new_row() {
    // The label is the module's to give; a console reads it back from the
    // declaration rather than deriving one from the slug.
    let h = Harness::new().await;
    let result = h
        .register(vec![labelled_flag(
            "network",
            "proxy_enabled",
            "Proxy enabled",
        )])
        .await;
    assert_eq!(result.errors, Vec::new());

    let stored = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    assert_eq!(
        stored.display_name.as_deref(),
        Some("Proxy enabled"),
        "the contributed label is stored"
    );
}

#[tokio::test]
async fn a_contributed_display_name_is_stored_trimmed() {
    // Search matches the stored text, so padding must not outlive the write.
    let h = Harness::new().await;
    h.register(vec![labelled_flag(
        "network",
        "proxy_enabled",
        "  Padded  ",
    )])
    .await;
    let stored = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    assert_eq!(stored.display_name.as_deref(), Some("Padded"));
}

#[tokio::test]
async fn a_changed_display_name_is_updated_in_place_and_moves_only_the_edit_tag() {
    // The label changes no effective value: `last_change_at` is the tag a
    // value write compares, and a label edit must not invalidate it. The edit
    // tag (`updated_at`) does move, so a console holding the old one is told.
    let h = Harness::new().await;
    h.register(vec![labelled_flag("network", "proxy_enabled", "Proxy")])
        .await;
    let before = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    h.set_value(before.id, Uuid::new_v4(), json!(true)).await;

    let result = h
        .register(vec![labelled_flag(
            "network",
            "proxy_enabled",
            "Egress proxy",
        )])
        .await;
    assert_eq!(result.updated, 1, "{result:?}");

    let after = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    assert_eq!(after.display_name.as_deref(), Some("Egress proxy"));
    assert!(after.updated_at > before.updated_at, "the edit tag moved");
    assert_eq!(
        after.last_change_at, before.last_change_at,
        "the value-resolution tag did not"
    );
    assert_eq!(
        h.values_of(after.id).await.len(),
        1,
        "every administrator-set value is left intact"
    );
    assert!(
        h.updated_events()
            .contains(&key("network", "proxy_enabled", 1).to_string()),
        "the change rides the existing in-place update event"
    );
}

#[tokio::test]
async fn re_registering_without_a_display_name_clears_the_stored_one() {
    // The owning module is the sole authority over its metadata, as it is for
    // the description: leaving the label out is saying it is gone.
    let h = Harness::new().await;
    h.register(vec![labelled_flag("network", "proxy_enabled", "Proxy")])
        .await;

    let result = h.register(vec![flag("network", "proxy_enabled")]).await;
    assert_eq!(result.updated, 1, "{result:?}");
    assert_eq!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .expect("row")
            .display_name,
        None,
        "omitting the label clears it"
    );
}

#[tokio::test]
async fn an_unchanged_display_name_is_not_an_update() {
    // A boot that changes nothing announces nothing; the label is part of the
    // metadata compared, not a reason to write on every start.
    let h = Harness::new().await;
    h.register(vec![labelled_flag("network", "proxy_enabled", "Proxy")])
        .await;
    let result = h
        .register(vec![labelled_flag("network", "proxy_enabled", "Proxy")])
        .await;
    assert_eq!((result.updated, result.registered), (0, 0), "{result:?}");
}

#[tokio::test]
async fn an_empty_or_over_long_display_name_refuses_that_item_and_names_the_field() {
    // A label a console cannot show is refused like any invalid field -- for
    // that item alone, with the field named, while its neighbours reconcile.
    let too_long = "x".repeat(257);
    for bad in ["", "   ", too_long.as_str()] {
        let h = Harness::new().await;
        let result = h
            .register(vec![
                flag("network", "before"),
                labelled_flag("network", "refused", bad),
                flag("network", "after"),
            ])
            .await;

        assert_eq!(
            result.registered, 2,
            "the other items are reconciled: {result:?}"
        );
        assert_eq!(result.errors.len(), 1, "{result:?}");
        let error = &result.errors[0];
        assert_eq!(error.key, key("network", "refused", 1).to_string());
        assert!(
            error.message.contains("display_name"),
            "the refusal names the field: {error:?}"
        );
        assert!(h.stored(&key("network", "refused", 1)).await.is_none());
        assert!(h.stored(&key("network", "before", 1)).await.is_some());
        assert!(h.stored(&key("network", "after", 1)).await.is_some());
    }
}

#[tokio::test]
async fn an_invalid_display_name_on_an_existing_declaration_leaves_the_row_untouched() {
    let h = Harness::new().await;
    h.register(vec![labelled_flag("network", "proxy_enabled", "Proxy")])
        .await;

    let result = h
        .register(vec![labelled_flag("network", "proxy_enabled", "   ")])
        .await;
    assert_eq!(result.errors.len(), 1, "{result:?}");
    assert_eq!(
        h.stored(&key("network", "proxy_enabled", 1))
            .await
            .expect("row")
            .display_name
            .as_deref(),
        Some("Proxy"),
        "a refused re-registration changes nothing"
    );
}

#[tokio::test]
async fn a_reactivation_carries_the_new_display_name() {
    let h = Harness::new().await;
    h.register(vec![labelled_flag("network", "proxy_enabled", "Old label")])
        .await;
    h.retire_as(MODULE, vec![key("network", "proxy_enabled", 1)])
        .await;

    let result = h
        .register(vec![labelled_flag("network", "proxy_enabled", "New label")])
        .await;
    assert_eq!(result.reactivated, 1, "{result:?}");
    let revived = h
        .stored(&key("network", "proxy_enabled", 1))
        .await
        .expect("row");
    assert_eq!(revived.status, DeclarationStatus::Active);
    assert_eq!(
        revived.display_name.as_deref(),
        Some("New label"),
        "the revival applies the module's current label, not the retired one"
    );
}

#[tokio::test]
async fn an_upgrade_gives_the_successor_row_the_contributed_display_name() {
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;

    let mut v2 = ContributedDeclaration::new(
        key("network", "listen_port", 2),
        NARROW_PORT.to_owned(),
        json!(8080),
        ScopeClass::Global,
    );
    v2.display_name = Some("  Listen port  ".to_owned());
    let result = h.register(vec![v2]).await;
    assert_eq!(result.errors, Vec::new());

    let successor = h
        .stored(&key("network", "listen_port", 2))
        .await
        .expect("v2");
    assert_eq!(
        successor.display_name.as_deref(),
        Some("Listen port"),
        "the successor carries the contributed, trimmed label"
    );
}

#[tokio::test]
async fn a_display_name_with_a_control_character_refuses_that_item_and_names_the_field() {
    // Same refusal as an empty label, for that item alone: the neighbours
    // still register.
    let h = Harness::new().await;
    let result = h
        .register(vec![
            flag("network", "before"),
            labelled_flag("network", "refused", "a\u{0}b"),
            flag("network", "after"),
        ])
        .await;

    assert_eq!(result.registered, 2, "{result:?}");
    assert_eq!(result.errors.len(), 1, "{result:?}");
    let error = &result.errors[0];
    assert_eq!(error.key, key("network", "refused", 1).to_string());
    assert!(
        error.message.contains("display_name"),
        "the refusal names the field: {error:?}"
    );
    assert!(h.stored(&key("network", "refused", 1)).await.is_none());
    assert!(h.stored(&key("network", "before", 1)).await.is_some());
    assert!(h.stored(&key("network", "after", 1)).await.is_some());
}

/// [`flag`] with a description of `chars` characters.
fn described_flag(category: &str, name: &str, chars: usize) -> ContributedDeclaration {
    let mut declaration = flag(category, name);
    declaration.description = Some("d".repeat(chars));
    declaration
}

#[tokio::test]
async fn a_description_over_the_bound_refuses_that_item_and_the_rest_reconcile() {
    // The bound the administrator's create and update apply, 4096
    // characters: one over it refuses the item with its own reason, one at
    // it registers, and the neighbours still register.
    let h = Harness::new().await;
    let result = h
        .register(vec![
            flag("network", "before"),
            described_flag("network", "refused", 4097),
            described_flag("network", "at_bound", 4096),
            flag("network", "after"),
        ])
        .await;

    assert_eq!(
        codes(&result),
        vec![reason::DESCRIPTION_TOO_LONG],
        "{result:?}"
    );
    assert_eq!(result.registered, 3, "{result:?}");
    let error = &result.errors[0];
    assert_eq!(error.key, key("network", "refused", 1).to_string());
    assert!(!error.message.contains(&"d".repeat(64)), "{error:?}");
    assert!(h.stored(&key("network", "refused", 1)).await.is_none());
    let at_bound = h
        .stored(&key("network", "at_bound", 1))
        .await
        .expect("registered");
    assert_eq!(at_bound.description.map(|d| d.chars().count()), Some(4096));

    // An update in place is refused alike, and the stored row is kept.
    let result = h
        .register(vec![described_flag("network", "at_bound", 4097)])
        .await;
    assert_eq!(
        codes(&result),
        vec![reason::DESCRIPTION_TOO_LONG],
        "{result:?}"
    );
    let kept = h
        .stored(&key("network", "at_bound", 1))
        .await
        .expect("still there");
    assert_eq!(kept.description.map(|d| d.chars().count()), Some(4096));
}

#[tokio::test]
async fn the_in_place_update_record_carries_the_old_and_new_display_name() {
    // The audit record is the only trace of a label edit by a module.
    let h = Harness::new().await;
    h.register(vec![labelled_flag("network", "proxy_enabled", "Proxy")])
        .await;
    h.register(vec![labelled_flag(
        "network",
        "proxy_enabled",
        "Egress proxy",
    )])
    .await;

    let records = h.audit.records();
    let change = records
        .iter()
        .rfind(|r| r.operation == AuditOperation::Change)
        .expect("the edit was recorded");
    let label = |image: Option<&crate::audit::AuditValue>| {
        serde_json::to_value(image.expect("an image")).expect("serialises")["value"]["display_name"]
            .clone()
    };
    assert_eq!(
        label(change.pre_image.as_ref()),
        json!("Proxy"),
        "the old label"
    );
    assert_eq!(
        label(change.post_image.as_ref()),
        json!("Egress proxy"),
        "the new label"
    );
}

#[tokio::test]
async fn a_credential_of_one_text_is_checked_as_that_text_when_its_setting_moves_to_a_new_major() {
    // The store keeps a string as itself, so a credential that reads as a
    // number, or as JSON, is still the text its tenant stored: under a type
    // of one string it fits, and is not held for review for looking like
    // something else.
    let h = Harness::new().await;
    let token = |major| {
        ContributedDeclaration::new(
            key("security", "api_token", major),
            SECRET.to_owned(),
            json!(""),
            ScopeClass::Cascading,
        )
    };
    assert!(h.register(vec![token(1)]).await.errors.is_empty());
    let predecessor = h
        .stored(&key("security", "api_token", 1))
        .await
        .expect("v1");
    let (digits, braces) = (Uuid::new_v4(), Uuid::new_v4());
    h.set_secret(predecessor.id, digits, "ref-digits", "123456")
        .await;
    h.set_secret(
        predecessor.id,
        braces,
        "ref-braces",
        r#"{"looks":"like json"}"#,
    )
    .await;

    let result = h.register(vec![token(2)]).await;

    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let successor = h
        .stored(&key("security", "api_token", 2))
        .await
        .expect("v2");
    let carried = h.values_of(successor.id).await;
    assert_eq!(carried.len(), 2);
    for row in &carried {
        assert!(!row.needs_review, "{:?}", row.needs_review_detail);
        assert!(row.secret_ref.is_some());
    }
}

/// Runs the upgrade of `contributed` over `predecessor` as it was read
/// before its lock was taken: the row the path selection handed over, whatever
/// has been committed to it since.
async fn upgrade_from(
    h: &Harness,
    contributed: &ContributedDeclaration,
    predecessor: Declaration,
) -> Result<Outcome, ItemError> {
    let service = ContributionService::new(
        DeclarationRepo,
        CategoryRepo,
        ValueRepo,
        Arc::new(GtsTypeValidator::new(catalogue())),
        Arc::new(RecordingRegistrar::default())
            as Arc<dyn crate::domain::contribution::SettingTypeRegistrar>,
        Arc::new(RecordingAudit::default()),
    );
    let admitted = admit(&contributed.key).expect("a contributed key");
    let derived = service
        .derive(contributed, Origin::Call)
        .await
        .expect("a value type");
    let conn = h.db.conn().expect("connection");
    service
        .upgrade(
            &conn,
            &AccessScope::allow_all(),
            MODULE,
            "request",
            contributed,
            &admitted,
            &derived,
            predecessor,
            Origin::Call,
            &CredentialChecks::default(),
        )
        .await
}

#[tokio::test]
async fn an_upgrade_whose_predecessor_was_retired_before_its_lock_writes_nothing() {
    // The predecessor is chosen before its lock is taken, so it may be
    // retired in between. The upgrade is handed the row as it was read before
    // that retirement committed, which is what the race leaves it with. It
    // decides nothing from there: what stands on the path now is for a fresh
    // read to say.
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let v1 = key("network", "listen_port", 1);
    let read_before = h.stored(&v1).await.expect("v1");
    assert_eq!(read_before.status, DeclarationStatus::Active);
    h.set_value(read_before.id, Uuid::new_v4(), json!(9090))
        .await;
    assert!(
        h.retire_as(MODULE, vec![v1.clone()])
            .await
            .errors
            .is_empty()
    );
    let retired = h.stored(&v1).await.expect("v1");

    let v2 = key("network", "listen_port", 2);
    let contributed = ContributedDeclaration::new(
        v2.clone(),
        NARROW_PORT.to_owned(),
        json!(8080),
        ScopeClass::Global,
    );
    let refused = upgrade_from(&h, &contributed, read_before)
        .await
        .expect_err("the path is to be read again");

    assert!(
        matches!(&refused, ItemError::Refused { code, .. } if *code == reason::PATH_CHANGED),
        "{refused:?}"
    );
    let after = h.stored(&v1).await.expect("v1");
    assert_eq!(after.status, DeclarationStatus::Retired);
    assert_eq!(after.updated_at, retired.updated_at, "v1 is not written");
    assert!(h.stored(&v2).await.is_none());
    assert_eq!(h.values_of(after.id).await.len(), 1);
}

/// A client over the repository that retires a row just before its lock,
/// on the harness's database.
fn client_retiring_before_lock(
    h: &Harness,
    armed: &Arc<std::sync::atomic::AtomicBool>,
) -> ContributionClient<JournalingDeclarations, CategoryRepo, ValueRepo, Arc<RecordingAudit>> {
    let service = Arc::new(ContributionService::new(
        JournalingDeclarations {
            journal: Arc::default(),
            retire_before_lock: Arc::clone(armed),
        },
        CategoryRepo,
        ValueRepo,
        Arc::new(GtsTypeValidator::new(catalogue())),
        Arc::new(RecordingRegistrar::default())
            as Arc<dyn crate::domain::contribution::SettingTypeRegistrar>,
        Arc::new(RecordingAudit::default()),
    ));
    ContributionClient::new(
        Arc::clone(&h.db),
        service,
        Arc::new(crate::domain::resolution::EffectiveCache::new(
            std::time::Duration::from_secs(30),
        )),
        Arc::new(RecordingPublisher::default()) as Arc<dyn crate::domain::ports::ChangePublisher>,
    )
}

#[tokio::test]
async fn an_item_whose_predecessor_is_retired_before_its_lock_is_read_again_from_the_path() {
    // The retirement lands between the read of the path and the lock, the
    // one moment it can. The first run writes nothing; the item is then run
    // again as any other, against the path as it now is — every major
    // retired — and gives what it would have given had the retirement come
    // first: a first registration, nothing carried.
    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let v1 = key("network", "listen_port", 1);
    let predecessor = h.stored(&v1).await.expect("v1");
    h.set_value(predecessor.id, Uuid::new_v4(), json!(9090))
        .await;
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let client = client_retiring_before_lock(&h, &armed);

    let v2 = key("network", "listen_port", 2);
    let result = client
        .register_declarations(
            &SecurityContext::anonymous(),
            MODULE.to_owned(),
            vec![ContributedDeclaration::new(
                v2.clone(),
                NARROW_PORT.to_owned(),
                json!(8080),
                ScopeClass::Global,
            )],
        )
        .await
        .expect("register succeeds");

    assert!(
        !armed.load(std::sync::atomic::Ordering::SeqCst),
        "the retirement landed before the lock"
    );
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.registered, 1);
    assert_eq!(
        h.stored(&v1).await.expect("v1").status,
        DeclarationStatus::Retired
    );
    let successor = h.stored(&v2).await.expect("v2");
    assert_eq!(successor.status, DeclarationStatus::Active);
    assert!(h.values_of(successor.id).await.is_empty());
    assert_eq!(h.values_of(predecessor.id).await.len(), 1);
}

#[tokio::test]
async fn the_secret_boundary_is_judged_against_the_predecessor_as_it_is_under_its_lock() {
    // The boundary is there for the values an upgrade carries. A predecessor
    // retired before its lock carries none, so it is not what refuses a
    // successor on the other side of the boundary: the path is read again.
    // One still active refuses it, whichever row was read before.
    let secret_successor = || {
        ContributedDeclaration::new(
            key("network", "listen_port", 2),
            SECRET.to_owned(),
            json!(""),
            ScopeClass::Global,
        )
    };
    let v1 = key("network", "listen_port", 1);
    let v2 = key("network", "listen_port", 2);

    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let read_before = h.stored(&v1).await.expect("v1");
    assert!(!read_before.has_secret_trait);
    assert!(
        h.retire_as(MODULE, vec![v1.clone()])
            .await
            .errors
            .is_empty()
    );
    let reread = upgrade_from(&h, &secret_successor(), read_before)
        .await
        .expect_err("the path is to be read again");
    assert!(
        matches!(&reread, ItemError::Refused { code, .. } if *code == reason::PATH_CHANGED),
        "{reread:?}"
    );
    assert!(h.stored(&v2).await.is_none());
    // Read again, the path has every major retired, and the successor is a
    // first registration whichever side of the boundary it is on.
    assert!(h.register(vec![secret_successor()]).await.errors.is_empty());
    assert!(h.stored(&v2).await.expect("v2").has_secret_trait);

    let h = Harness::new().await;
    h.register(vec![port("listen_port", json!(8080))]).await;
    let active = h.stored(&v1).await.expect("v1");
    let refused = upgrade_from(&h, &secret_successor(), active)
        .await
        .expect_err("values would cross the boundary");
    assert!(
        matches!(&refused, ItemError::Refused { code, .. } if *code == reason::SECRETNESS_CHANGED),
        "{refused:?}"
    );
    assert!(h.stored(&v2).await.is_none());
    assert_eq!(
        h.stored(&v1).await.expect("v1").status,
        DeclarationStatus::Active
    );
}

#[tokio::test]
async fn an_upgrade_does_not_carry_a_credential_nobody_checked() {
    // The credentials are read before the upgrade's transaction. One set
    // after that read has no verdict when the upgrade meets its row, and the
    // upgrade stops there, before anything is written.
    let h = Harness::new().await;
    let token = |major| {
        ContributedDeclaration::new(
            key("security", "api_token", major),
            SECRET.to_owned(),
            json!(""),
            ScopeClass::Cascading,
        )
    };
    assert!(h.register(vec![token(1)]).await.errors.is_empty());
    let v1 = key("security", "api_token", 1);
    let predecessor = h.stored(&v1).await.expect("v1");
    h.set_secret(predecessor.id, Uuid::new_v4(), "ref-late", "t0ken")
        .await;

    let service = ContributionService::new(
        DeclarationRepo,
        CategoryRepo,
        ValueRepo,
        Arc::new(GtsTypeValidator::new(catalogue())),
        Arc::new(RecordingRegistrar::default())
            as Arc<dyn crate::domain::contribution::SettingTypeRegistrar>,
        Arc::new(RecordingAudit::default()),
    );
    let contributed = token(2);
    let admitted = admit(&contributed.key).expect("a contributed key");
    let derived = service
        .derive(&contributed, Origin::Call)
        .await
        .expect("a value type");
    let refused = {
        let conn = h.db.conn().expect("connection");
        service
            .upgrade(
                &conn,
                &AccessScope::allow_all(),
                MODULE,
                "request",
                &contributed,
                &admitted,
                &derived,
                predecessor.clone(),
                Origin::Call,
                &CredentialChecks::default(),
            )
            .await
            .expect_err("a credential with no verdict")
    };

    assert!(
        matches!(&refused, ItemError::Refused { code, .. } if *code == reason::CREDENTIALS_CHANGED),
        "{refused:?}"
    );
    let kept = h.stored(&v1).await.expect("v1");
    assert_eq!(kept.status, DeclarationStatus::Active);
    assert_eq!(kept.updated_at, predecessor.updated_at, "untouched");
    assert!(h.stored(&contributed.key).await.is_none());
}

// --- the end-of-pass cache broadcast ------------------------------------------

mod coherence {
    use super::*;
    use crate::domain::coherence::testing::RecordingGateway;

    fn keys(event: &event_broker_sdk::EventV1) -> Vec<String> {
        event.data().expect("body")["changed_keys"]
            .as_array()
            .expect("keys")
            .iter()
            .map(|k| k.as_str().expect("key").to_owned())
            .collect()
    }

    fn change_set(event: &event_broker_sdk::EventV1) -> String {
        event.data().expect("body")["change_set_id"]
            .as_str()
            .expect("an id")
            .to_owned()
    }

    #[tokio::test]
    async fn a_pass_of_new_and_unchanged_declarations_publishes_nothing() {
        let gateway = Arc::new(RecordingGateway::ready(Uuid::new_v4()));
        let (h, metrics) = Harness::hooked(&gateway).await;
        h.register(vec![flag("network", "proxy_enabled")]).await;
        h.register(vec![flag("network", "proxy_enabled")]).await;
        let mut described = flag("network", "proxy_enabled");
        described.description = Some("words only".to_owned());
        h.register(vec![described]).await;
        assert!(gateway.events().is_empty());
        assert!(metrics.all().is_empty());
    }

    #[tokio::test]
    async fn a_pass_publishes_once_under_one_id_naming_every_key_it_changed() {
        let gateway = Arc::new(RecordingGateway::ready(Uuid::new_v4()));
        let root = gateway.root.expect("root");
        let (h, metrics) = Harness::hooked(&gateway).await;
        h.register(vec![
            flag("network", "a"),
            flag("network", "b"),
            port("listen_port", json!(8080)),
        ])
        .await;
        h.retire_as(MODULE, vec![key("network", "b", 1)]).await;
        assert_eq!(
            gateway.events().len(),
            1,
            "the retire pass announced itself"
        );
        let before = gateway.events().len();

        // One pass: a reclassification (a), a revival (b), an upgrade (port).
        let mut reclassified = flag("network", "a");
        reclassified.data_classification = Some(ContributedClassification::Pii);
        let v2 = ContributedDeclaration::new(
            key("network", "listen_port", 2),
            NARROW_PORT.to_owned(),
            json!(8080),
            ScopeClass::Global,
        );
        let result = h
            .register(vec![reclassified, flag("network", "b"), v2])
            .await;
        assert_eq!(result.errors, Vec::new());

        let events = gateway.events();
        assert_eq!(events.len() - before, 1, "one broadcast for the pass");
        let event = events.last().expect("the pass's broadcast");
        assert_eq!(event.subject_tenant(), root, "under the root tenant");
        assert_eq!(
            event.data().expect("body")["tenant"],
            json!(root.to_string())
        );
        assert_eq!(
            keys(event),
            [
                key("network", "a", 1).to_string(),
                key("network", "b", 1).to_string(),
                key("network", "listen_port", 2).to_string(),
                key("network", "listen_port", 1).to_string(),
            ],
            "the upgrade names the successor and the predecessor"
        );
        assert!(Uuid::parse_str(&change_set(event)).is_ok());
        assert_eq!(metrics.all(), ["sent", "sent"]);
    }

    #[tokio::test]
    async fn two_passes_mint_two_ids_and_a_retire_pass_names_what_it_retired() {
        let gateway = Arc::new(RecordingGateway::ready(Uuid::new_v4()));
        let (h, _) = Harness::hooked(&gateway).await;
        h.register(vec![flag("network", "a"), flag("network", "b")])
            .await;
        h.retire_as(MODULE, vec![key("network", "a", 1), key("network", "b", 1)])
            .await;
        let mut reclassified = flag("network", "a");
        reclassified.data_classification = Some(ContributedClassification::Pii);
        h.register(vec![flag("network", "b"), reclassified.clone()])
            .await;
        let events = gateway.events();
        assert_eq!(events.len(), 2);
        assert_eq!(
            keys(&events[0]),
            [
                key("network", "a", 1).to_string(),
                key("network", "b", 1).to_string()
            ]
        );
        assert_ne!(change_set(&events[0]), change_set(&events[1]));
    }

    #[tokio::test]
    async fn an_in_place_domain_affinity_change_is_a_reclassification() {
        let gateway = Arc::new(RecordingGateway::ready(Uuid::new_v4()));
        let (h, _) = Harness::hooked(&gateway).await;
        h.register(vec![flag("network", "a")]).await;
        let mut moved = flag("network", "a");
        moved.domain_affinity = Some("network".to_owned());
        h.register(vec![moved]).await;
        assert_eq!(gateway.events().len(), 1);
    }

    #[tokio::test]
    async fn a_pass_before_the_root_tenant_is_known_is_skipped_and_still_succeeds() {
        let mut gateway = RecordingGateway::ready(Uuid::new_v4());
        gateway.root = None;
        gateway.state.root_tenant_known = false;
        let gateway = Arc::new(gateway);
        let (h, metrics) = Harness::hooked(&gateway).await;
        h.register(vec![flag("network", "a")]).await;
        let result = h.retire_as(MODULE, vec![key("network", "a", 1)]).await;
        assert_eq!(result.retired, 1, "the retire stands");
        assert_eq!(metrics.all(), ["skipped"]);
        assert!(gateway.events().is_empty());
    }

    #[tokio::test]
    async fn without_a_broker_a_pass_counts_skipped_and_its_result_is_unchanged() {
        let gateway = Arc::new(RecordingGateway::without_broker());
        let (h, metrics) = Harness::hooked(&gateway).await;
        h.register(vec![flag("network", "a")]).await;
        let result = h.retire_as(MODULE, vec![key("network", "a", 1)]).await;
        assert_eq!(result.retired, 1);
        assert_eq!(metrics.all(), ["skipped"]);
    }
}

#[tokio::test]
async fn a_type_the_registry_will_never_take_costs_its_declaration_alone() {
    // Neither verdict passes with time, so a set stopped at such a declaration
    // would be stopped there at every start of its gear.
    let verdicts: [(crate::test_support::Failure, &str); 2] = [
        (
            || DomainError::SettingTypeDeleted {
                detail: "deleted".to_owned(),
            },
            reason::SETTING_TYPE_DELETED,
        ),
        (
            || DomainError::Validation {
                field: "value_type_id".to_owned(),
                code: crate::field::VALUE_TYPE_UNSUPPORTED,
                message: "at major 0".to_owned(),
            },
            reason::VALUE_TYPE_UNSUPPORTED,
        ),
    ];
    for (verdict, code) in verdicts {
        let h = Harness::new().await;
        let v1 = key("network", "proxy", 1);
        let (v2, new) = (key("network", "proxy", 2), key("limits", "strict", 1));
        let declared = |key: &SettingKey| {
            ContributedDeclaration::new(
                key.clone(),
                BOOL.to_owned(),
                json!(false),
                ScopeClass::Cascading,
            )
        };
        h.register(vec![declared(&v1)]).await;
        let predecessor = h.stored(&v1).await.expect("v1");
        h.registrar
            .refused
            .lock()
            .expect("lock")
            .extend([(v2.to_string(), verdict), (new.to_string(), verdict)]);

        let result = h
            .register(vec![declared(&v2), declared(&new), flag("dns", "strict")])
            .await;

        assert_eq!(codes(&result), vec![code, code]);
        assert_eq!(result.registered, 1, "the next declaration is still taken");
        assert!(h.stored(&key("dns", "strict", 1)).await.is_some());
        // Nothing of either is kept: the predecessor stays in force, and the
        // category made for the new one is gone.
        let kept = h.stored(&v1).await.expect("v1 is still there");
        assert_eq!(kept.id, predecessor.id);
        assert_eq!(kept.status, DeclarationStatus::Active);
        assert!(h.stored(&v2).await.is_none());
        assert!(h.stored(&new).await.is_none());
        assert!(!h.category_exists("limits").await);
    }
}

//! Tests for the gear scaffold's startup contract.
//!
//! `Gear::init` needs a live `GearCtx` (database capability, config provider),
//! so its happy path belongs to the integration suite. What is pinned here is
//! the part that must hold before any of that: the gear must not hand out
//! resources it has not acquired.
//!
//! Log-capture assertions assume one process per test (nextest, as the gear's
//! `make` targets run) and may flake under plain `cargo test`.

use super::SettingsService;
use crate::domain::declaration::DeclarationStatus;
use crate::domain::error::DomainError;
use crate::domain::metric_labels::DeclarationSource;
use crate::test_support::RecordingLifecycleMetrics;

#[test]
fn an_uninitialized_gear_refuses_to_hand_out_config() {
    // Returning a default here instead of an error is exactly the failure the
    // fail-closed bootstrap exists to prevent, one layer up.
    let gear = SettingsService::default();
    assert!(gear.config().is_err());
}

#[test]
fn an_uninitialized_gear_refuses_to_hand_out_the_database() {
    let gear = SettingsService::default();
    assert!(gear.db().is_err());
}

#[test]
fn the_accessor_errors_name_the_gear() {
    // Startup failures are read in aggregated logs where the message may be the
    // only clue which gear produced it.
    let gear = SettingsService::default();
    let err = gear.config().expect_err("uninitialized");
    assert!(err.to_string().contains("settings-service"), "got `{err}`");
}

#[test]
fn the_gear_hands_its_migrations_to_the_capability() {
    // The capability is the only route by which ToolKit learns there is a schema
    // to apply. A harness that existed but was never handed over would leave the
    // gear starting cleanly against a database it had never migrated.
    use sea_orm_migration::MigratorTrait;
    use toolkit::DatabaseCapability;

    let gear = SettingsService::default();
    let handed_over: Vec<String> = gear
        .migrations()
        .iter()
        .map(|m| m.name().to_owned())
        .collect();
    let harness: Vec<String> = crate::infra::storage::migrations::Migrator::migrations()
        .iter()
        .map(|m| m.name().to_owned())
        .collect();

    assert!(!handed_over.is_empty());
    assert_eq!(
        handed_over, harness,
        "the capability must expose the harness itself, not a separate list"
    );
}

#[test]
fn an_uninitialized_gear_refuses_to_hand_out_the_enforcer() {
    // Handing back a permissive default here would turn every unenforced
    // handler into an allow. There is no default to hand back.
    let gear = SettingsService::default();
    assert!(gear.enforcer().is_err());
}

#[test]
fn an_uninitialized_gear_refuses_to_hand_out_the_names() {
    // The name resolver is built at init with the hub's optional directory;
    // a default here would answer for a hub it never saw.
    let gear = SettingsService::default();
    assert!(gear.names().is_err());
}

#[test]
fn an_uninitialized_gear_refuses_to_hand_out_the_validator() {
    // A default validator that accepted everything would be the vacuous pass
    // the fail-closed rule exists to prevent.
    let gear = SettingsService::default();
    assert!(gear.validator().is_err());
}

#[test]
fn an_uninitialized_gear_refuses_to_hand_out_every_service_it_builds() {
    // Each of these is reached by a route handler on the first request. A
    // `OnceLock` that answered with a default would put a half-built service
    // behind a live endpoint; an error keeps the failure at startup, where the
    // operator is still watching.
    let gear = SettingsService::default();
    let refusals = [
        gear.resolver().err().map(|e| e.to_string()),
        gear.writes().err().map(|e| e.to_string()),
        gear.access().err().map(|e| e.to_string()),
        gear.hierarchy().err().map(|e| e.to_string()),
    ];
    for refusal in refusals {
        let message = refusal.expect("an uninitialized accessor refuses");
        assert!(
            message.contains("settings-service") && message.contains("not initialized"),
            "got `{message}`"
        );
    }
}

/// A gear holding nothing but the write coordinator, which is all the managed
/// lifecycle touches.
fn gear_with_writes(
    inner: &crate::test_support::ResolutionHarness,
    secrets: &std::sync::Arc<crate::test_support::RecordingSecrets>,
) -> std::sync::Arc<SettingsService> {
    let writes = crate::test_support::write_coordinator(
        inner,
        std::sync::Arc::clone(secrets),
        std::sync::Arc::new(crate::test_support::RecordingPublisher::default()),
        std::sync::Arc::new(crate::test_support::FixedStepUp::verified()),
    );
    let gear = SettingsService::default();
    gear.writes
        .set(writes)
        .map_err(|_| "already set")
        .expect("a fresh gear");
    // The lifecycle also runs the audit retention pass, over the database
    // with the configured default.
    gear.db
        .set(std::sync::Arc::clone(&inner.db))
        .map_err(|_| "already set")
        .expect("a fresh gear");
    gear.config
        .set(std::sync::Arc::new(
            serde_json::from_value(serde_json::json!({})).expect("the defaults parse"),
        ))
        .map_err(|_| "already set")
        .expect("a fresh gear");
    // The lifecycle also repeats the comparison of the registry's setting
    // types with this process's; here neither holds one.
    gear.published_watch
        .set(std::sync::Arc::new(
            crate::infra::process_published_settings::PublishedTypeWatch::new(
                std::sync::Arc::new(NothingPublished),
                std::sync::Arc::new(
                    crate::infra::process_published_settings::ProcessPublishedSettings::from_documents([]),
                ),
            ),
        ))
        .map_err(|_| "already set")
        .expect("a fresh gear");
    // `serve` also runs the cache invalidation consumer; with no broker in the
    // hub it only waits.
    gear.cache
        .set(std::sync::Arc::new(
            crate::domain::resolution::EffectiveCache::new(std::time::Duration::from_secs(30)),
        ))
        .map_err(|_| "already set")
        .expect("a fresh gear");
    gear.event_broker
        .set(std::sync::Arc::new(
            crate::infra::event_broker::EventBrokerClient::new(
                std::sync::Arc::new(toolkit::ClientHub::new()),
                std::sync::Arc::new(crate::test_support::FixedScope(uuid::Uuid::from_u128(1))),
                std::time::Duration::from_secs(2),
                uuid::Uuid::from_u128(2),
            ),
        ))
        .map_err(|_| "already set")
        .expect("a fresh gear");
    // ... and the activation delivery loop, which idles without a broker.
    let config = gear.config().expect("set above");
    let hierarchy: std::sync::Arc<dyn crate::domain::resolution::TenantHierarchy> =
        std::sync::Arc::new(crate::test_support::FakeHierarchy::default());
    gear.bind_notifications(
        &config,
        &crate::infra::storage::audit_store::AuditStore::default(),
        &hierarchy,
    )
    .expect("the notification half binds");
    // ... and the activation client, whose stop the lifecycle awaits: over a
    // service that answers nothing, with no broker in its hub.
    gear.activations
        .set(std::sync::Arc::new(
            crate::infra::activation_client::ActivationClient::new(
                crate::infra::activation_client::ConsumerDeps {
                    backend: std::sync::Arc::new(NoService),
                    reader: std::sync::Arc::new(NoService),
                    metrics: gear.notify_metrics().expect("bound above"),
                    hub: std::sync::Arc::new(toolkit::ClientHub::new()),
                    timing: crate::infra::activation_client::ClientTiming::standard(),
                    identity: settings_service_sdk::InstanceIdentity::process().clone(),
                },
            ),
        ))
        .map_err(|_| "already set")
        .expect("a fresh gear");
    std::sync::Arc::new(gear)
}

/// A registry that holds no setting type.
struct NothingPublished;

#[async_trait::async_trait]
impl crate::domain::contribution::PublishedSettings for NothingPublished {
    async fn list(
        &self,
    ) -> Result<Vec<crate::domain::contribution::PublishedSetting>, crate::domain::error::DomainError>
    {
        Ok(Vec::new())
    }
}

/// The service behind the activation client of the lifecycle tests: nothing
/// subscribes through it, so it only refuses.
struct NoService;

fn unavailable() -> DomainError {
    DomainError::Unavailable {
        detail: "no service in this test".to_owned(),
    }
}

#[async_trait::async_trait]
impl crate::infra::activation_client::ActivationBackend for NoService {
    async fn register(
        &self,
        _: &toolkit_security::SecurityContext,
        _: &settings_service_sdk::SettingKey,
        _: uuid::Uuid,
        _: settings_service_sdk::SubscriptionMode,
        _: &settings_service_sdk::InstanceIdentity,
    ) -> Result<(), crate::infra::activation_client::RegisterError> {
        Err(crate::infra::activation_client::RegisterError::Unavailable(
            "internal".to_owned(),
        ))
    }

    async fn unsubscribe(
        &self,
        _: &toolkit_security::SecurityContext,
        _: &settings_service_sdk::SettingKey,
        _: uuid::Uuid,
        _: uuid::Uuid,
    ) -> Result<(), crate::infra::activation_client::UnsubscribeFailure> {
        Err(crate::infra::activation_client::UnsubscribeFailure::Unavailable)
    }

    async fn report(
        &self,
        _: &toolkit_security::SecurityContext,
        _: crate::domain::activation::BackResponse,
    ) -> Result<crate::domain::activation::ReportResult, DomainError> {
        Err(unavailable())
    }
}

#[async_trait::async_trait]
impl settings_service_sdk::api::SettingsReaderClient for NoService {
    async fn get_effective(
        &self,
        _: &toolkit_security::SecurityContext,
        _: settings_service_sdk::models::GetEffectiveRequest,
    ) -> Result<
        settings_service_sdk::models::EffectiveValueResponse,
        toolkit_canonical_errors::CanonicalError,
    > {
        Err(unavailable().into())
    }

    async fn get_effective_bulk(
        &self,
        _: &toolkit_security::SecurityContext,
        _: settings_service_sdk::api::BulkSelector,
        _: String,
    ) -> Result<Vec<settings_service_sdk::api::BulkOutcome>, toolkit_canonical_errors::CanonicalError>
    {
        Err(unavailable().into())
    }

    async fn resolve_secret(
        &self,
        _: &toolkit_security::SecurityContext,
        _: settings_service_sdk::SecretHandle,
    ) -> Result<secrecy::SecretString, toolkit_canonical_errors::CanonicalError> {
        Err(unavailable().into())
    }
}

/// Stage an expired secret directly, the way an abandoned stage leaves one.
async fn seed_expired_stage(
    inner: &crate::test_support::ResolutionHarness,
    secrets: &crate::test_support::RecordingSecrets,
    declaration_id: uuid::Uuid,
) -> uuid::Uuid {
    use crate::domain::secrets::pending::{PendingSecretDraft, PendingSecretRepository as _};
    secrets.seed("abandoned-ref", "hunter2");
    let conn = inner.db.conn().expect("connection");
    crate::infra::storage::pending_secret_repo::PendingSecretRepo
        .insert(
            &conn,
            &toolkit_security::AccessScope::allow_all(),
            PendingSecretDraft {
                declaration_id,
                tenant_id: inner.tree.root,
                subject_id: "someone who walked away".to_owned(),
                secret_ref: "abandoned-ref".to_owned(),
                expires_at: time::OffsetDateTime::now_utc() - time::Duration::minutes(1),
            },
        )
        .await
        .expect("a staged secret")
        .id
}

#[tokio::test]
async fn the_managed_lifecycle_sweeps_abandoned_stages_and_stops_when_cancelled() {
    // The gear's only long-running work. It has to announce readiness, release
    // what nobody claimed, and return when the runtime cancels it — a sweep
    // that outlived cancellation would hold the shutdown open past its timeout.
    use crate::domain::secrets::pending::PendingSecretRepository as _;

    let inner = crate::test_support::ResolutionHarness::new().await;
    let id = inner
        .declare_typed(
            "api_token",
            "cascading",
            serde_json::json!(""),
            crate::test_support::SECRET,
            "secret",
        )
        .await;
    let secrets = std::sync::Arc::new(crate::test_support::RecordingSecrets::default());
    let pending_id = seed_expired_stage(&inner, &secrets, id).await;
    let gear = gear_with_writes(&inner, &secrets);

    let cancel = tokio_util::sync::CancellationToken::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(SettingsService::serve(
        std::sync::Arc::clone(&gear),
        cancel.clone(),
        toolkit::lifecycle::ReadySignal::from_sender(tx),
    ));

    rx.await.expect("the sweep announces readiness");
    // The sweep's database work runs on the blocking pool, so the release
    // lands on another thread at a time this task cannot observe directly.
    // The wait is therefore on the clock and not on scheduler turns: a
    // fixed number of `yield_now`s is a race, and a slow machine loses it.
    // The store release is the pass's last step, so waiting for it waits for
    // the whole of it.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !secrets.held().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first tick releases what has expired");

    let conn = inner.db.conn().expect("connection");
    let scope = toolkit_security::AccessScope::allow_all();
    assert!(
        crate::infra::storage::pending_secret_repo::PendingSecretRepo
            .find(&conn, &scope, pending_id)
            .await
            .expect("a readable table")
            .is_none(),
        "and the row goes with the entry"
    );

    cancel.cancel();
    serving
        .await
        .expect("the task joins")
        .expect("and returns cleanly");
}

#[tokio::test]
async fn the_managed_lifecycle_refuses_to_start_before_init() {
    // `serve` is the runtime's entry point, so it runs whether or not init
    // reached the write coordinator. Announcing readiness first and failing
    // afterwards would flip the gear to Running with nothing behind it.
    let gear = std::sync::Arc::new(SettingsService::default());
    let (tx, rx) = tokio::sync::oneshot::channel();
    let outcome = SettingsService::serve(
        gear,
        tokio_util::sync::CancellationToken::new(),
        toolkit::lifecycle::ReadySignal::from_sender(tx),
    )
    .await;
    assert!(outcome.is_err(), "an uninitialized gear has nothing to run");
    assert!(rx.await.is_err(), "and it never announced readiness");
}

#[tokio::test]
async fn a_sweep_pass_that_finds_nothing_is_not_an_event() {
    // The pass runs once a minute forever; only a release is worth a line.
    let inner = crate::test_support::ResolutionHarness::new().await;
    let secrets = std::sync::Arc::new(crate::test_support::RecordingSecrets::default());
    let writes = crate::test_support::write_coordinator(
        &inner,
        std::sync::Arc::clone(&secrets),
        std::sync::Arc::new(crate::test_support::RecordingPublisher::default()),
        std::sync::Arc::new(crate::test_support::FixedStepUp::verified()),
    );
    SettingsService::sweep_once(&writes, &tokio_util::sync::CancellationToken::new()).await;
    assert!(secrets.held().is_empty());
}

#[tokio::test]
async fn a_store_that_cannot_release_keeps_the_row_for_the_next_tick_which_releases_it() {
    // The entry is released first and the row removed after: a store that
    // cannot answer leaves the row as the durable handle on the entry, and
    // the pass goes on — a sweep that stopped on it would let the expired
    // rows behind it pile up forever. The next tick tries again.
    use crate::domain::secrets::pending::PendingSecretRepository as _;

    let inner = crate::test_support::ResolutionHarness::new().await;
    let id = inner
        .declare_typed(
            "api_token",
            "cascading",
            serde_json::json!(""),
            crate::test_support::SECRET,
            "secret",
        )
        .await;
    let secrets = std::sync::Arc::new(crate::test_support::RecordingSecrets::default());
    let pending_id = seed_expired_stage(&inner, &secrets, id).await;
    let writes = crate::test_support::write_coordinator(
        &inner,
        std::sync::Arc::clone(&secrets),
        std::sync::Arc::new(crate::test_support::RecordingPublisher::default()),
        std::sync::Arc::new(crate::test_support::FixedStepUp::verified()),
    );
    secrets.go_down();

    SettingsService::sweep_once(&writes, &tokio_util::sync::CancellationToken::new()).await;

    let conn = inner.db.conn().expect("connection");
    let scope = toolkit_security::AccessScope::allow_all();
    assert!(
        crate::infra::storage::pending_secret_repo::PendingSecretRepo
            .find(&conn, &scope, pending_id)
            .await
            .expect("a readable table")
            .is_some(),
        "the row stays while the entry is unreleased: it is what the next pass retries by"
    );
    assert_eq!(secrets.held(), vec!["abandoned-ref".to_owned()]);

    // The store is back: the next tick releases the entry and drops the row.
    secrets
        .unavailable
        .store(false, std::sync::atomic::Ordering::SeqCst);
    SettingsService::sweep_once(&writes, &tokio_util::sync::CancellationToken::new()).await;
    assert!(
        crate::infra::storage::pending_secret_repo::PendingSecretRepo
            .find(&conn, &scope, pending_id)
            .await
            .expect("a readable table")
            .is_none()
    );
    assert!(secrets.held().is_empty());
    assert_eq!(
        secrets.deleted.lock().expect("lock").as_slice(),
        ["abandoned-ref".to_owned()]
    );
}

// ── Init, over a real context ────────────────────────────────────────────────

use std::sync::Arc;

use serde_json::{Value, json};
use toolkit::{ClientHub, ConfigProvider, Gear as _, GearCtx, RestApiCapability as _};
use tower::ServiceExt as _;
use uuid::Uuid;

/// A config provider answering one gear from one document.
struct FixedConfig(Value);

impl ConfigProvider for FixedConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        (gear == SettingsService::MODULE_NAME).then_some(&self.0)
    }
}

/// A gear of this process that publishes the setting types its configuration
/// lists, as an owning gear publishes its own with its manifest.
const FIXTURE: &str = "published-fixture";

fn fixture_setting_types(
    inputs: &toolkit::gts_publication::GtsPublicationInputs<'_>,
) -> anyhow::Result<Vec<(gts::GtsId, Value)>> {
    #[derive(serde::Deserialize, Default)]
    struct Fixture {
        #[serde(default)]
        setting_types: Vec<Value>,
    }
    let fixture: Fixture = inputs.config_or_default()?;
    fixture
        .setting_types
        .into_iter()
        .map(|document| {
            let id = document
                .get("$id")
                .and_then(Value::as_str)
                .and_then(|id| id.strip_prefix("gts://"))
                .ok_or_else(|| anyhow::anyhow!("a fixture type names no `$id`"))?;
            Ok((gts::GtsId::try_new(id)?, document))
        })
        .collect()
}

fn fixture_backend(
    _: &ClientHub,
) -> anyhow::Result<toolkit::gts_publication::GtsPublicationBackend> {
    anyhow::bail!("the fixture publishes nothing to a registry")
}

fn fixture_wire(
    _: &ClientHub,
    _: Arc<dyn toolkit::discovery::EndpointResolver>,
    _: toolkit::contract_support::wiring::ClientTuning,
) -> anyhow::Result<toolkit::discovery::WireOutcome> {
    anyhow::bail!("the fixture wires no registry client")
}

static FIXTURE_PUBLICATION: toolkit::gts_publication::GtsPublicationDescriptor =
    toolkit::gts_publication::GtsPublicationDescriptor {
        gear: FIXTURE,
        publisher_version: "1.0.0",
        declarations: Vec::new,
        entities: Some(fixture_setting_types),
        backend: fixture_backend,
        provider: "types-registry",
        wire: fixture_wire,
    };

toolkit::inventory::submit! {
    toolkit::gts_publication::GtsPublicationRegistration(&FIXTURE_PUBLICATION)
}

/// The configuration of a process in which the fixture gear publishes
/// `setting_types` and this gear takes every default.
struct ProcessConfig {
    settings: Value,
    fixture: Value,
}

impl ConfigProvider for ProcessConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        match gear {
            SettingsService::MODULE_NAME => Some(&self.settings),
            FIXTURE => Some(&self.fixture),
            _ => None,
        }
    }
}

/// A context over a migrated in-memory database and a wired hub, in a process
/// whose fixture gear publishes `setting_types`.
async fn context_publishing(setting_types: Vec<Value>) -> GearCtx {
    let db = crate::test_support::sqlite_provider().await;
    GearCtx::new(
        SettingsService::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(ProcessConfig {
            settings: json!({ "config": {} }),
            fixture: json!({ "config": { "setting_types": setting_types } }),
        }),
        wired_hub(),
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db((*db).clone())
}

/// A hub holding the client init resolves and both of the registry's contracts,
/// answering from `platform`.
fn hub_over(
    platform: &Arc<types_registry_sdk::testing_platform::MockTypesRegistry>,
) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    platform.install(&hub);
    hub.register::<dyn credstore_sdk::CredStoreClientV2>(Arc::new(
        credstore_sdk::test_util::MockCredStoreClient::empty(),
    ));
    hub
}

/// A registry holding what this gear publishes and nothing of another gear's.
fn published_registry() -> Arc<types_registry_sdk::testing_platform::MockTypesRegistry> {
    let registry = Arc::new(types_registry_sdk::testing_platform::MockTypesRegistry::new());
    registry.seed_inventory();
    registry
}

/// A hub holding the clients init resolves.
fn wired_hub() -> Arc<ClientHub> {
    hub_over(&published_registry())
}

/// A setting type an owning gear published under the second base, `value`
/// being the schema of its value.
fn published_setting(derived: &str, value: &Value) -> (String, Value) {
    let base = settings_service_sdk::gts::SETTING_TYPE_BASE_V2;
    let id = format!("{base}{derived}");
    let document = json!({
        "$id": format!("gts://{id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Default billing timing",
        "allOf": [{ "$ref": format!("gts://{base}") }],
        "properties": { "value": value },
        "x-gts-traits": { "scope_class": "local", "data_classification": "public" }
    });
    (id, document)
}

/// A context over a migrated in-memory database, a wired hub, and the given
/// `config` section.
async fn context_with(section: Value, hub: Arc<ClientHub>) -> GearCtx {
    let db = crate::test_support::sqlite_provider().await;
    GearCtx::new(
        SettingsService::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({ "config": section }))),
        hub,
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db((*db).clone())
}

/// The ordinary deployment: nothing configured, every default taken.
async fn default_context() -> GearCtx {
    context_with(json!({}), wired_hub()).await
}

#[tokio::test]
async fn init_fills_every_lock_and_binds_both_sdk_traits_into_the_hub() {
    // The two traits are how every other gear reaches settings: one to read an
    // effective value, one to contribute a declaration from its own init. A
    // gear that came up without binding them would leave its consumers
    // resolving nothing, and they resolve *after* us by construction.
    let hub = wired_hub();
    let ctx = context_with(json!({}), Arc::clone(&hub)).await;
    let gear = SettingsService::default();
    gear.init(&ctx).await.expect("init over a live context");

    for accessor in [
        gear.config().is_ok(),
        gear.db().is_ok(),
        gear.enforcer().is_ok(),
        gear.validator().is_ok(),
        gear.resolver().is_ok(),
        gear.writes().is_ok(),
        gear.access().is_ok(),
        gear.hierarchy().is_ok(),
        gear.names().is_ok(),
    ] {
        assert!(accessor, "init leaves no accessor empty");
    }
    assert!(
        hub.get::<dyn settings_service_sdk::api::SettingsReaderClient>()
            .is_ok(),
        "the reader is bound"
    );
    assert!(
        hub.get::<dyn settings_service_sdk::api::SettingsContributionClient>()
            .is_ok(),
        "and the contribution door with it"
    );
}

#[tokio::test]
async fn init_takes_the_design_fixed_defaults_when_nothing_is_configured() {
    let ctx = default_context().await;
    let gear = SettingsService::default();
    gear.init(&ctx).await.expect("init");
    let config = gear.config().expect("config");
    assert_eq!(config.cache_ttl_seconds, 30);
    assert_eq!(config.cache_max_entries, 500_000);
    assert_eq!(config.publish_timeout_seconds, 2);
    assert_eq!(config.mutation_lock_wait_seconds, 10);
    assert_eq!(config.redeliver_interval_seconds, 30);
    assert_eq!(config.audit_retention_days, 365);
    assert_eq!(config.step_up.max_age_seconds, 300);
}

#[tokio::test]
async fn init_binds_the_event_broker_client_without_resolving_the_broker() {
    // The hub of the default context holds no broker: init still succeeds, and
    // the client it bound has resolved nothing.
    let ctx = default_context().await;
    let gear = SettingsService::default();
    gear.init(&ctx)
        .await
        .expect("init with no broker in the hub");
    let client = gear.event_broker().expect("the client is bound");
    assert!(client.broker().is_none());
    assert!(!client.state().root_tenant_known);
}

#[tokio::test]
async fn a_second_init_is_refused_rather_than_quietly_rebuilding() {
    // `OnceLock::set` failing is the only signal that the runtime called init
    // twice; swallowing it would leave two resolvers over one database, each
    // with its own cache.
    let gear = SettingsService::default();
    gear.init(&default_context().await).await.expect("first");
    let err = gear
        .init(&default_context().await)
        .await
        .expect_err("second");
    assert!(
        err.to_string().contains("already initialized"),
        "got `{err}`"
    );
}

#[tokio::test]
async fn init_refuses_a_retention_shorter_than_the_platform_keeps() {
    // Below twelve months the store would prune what the platform is required
    // to hold, and the pruning would be invisible.
    let ctx = context_with(json!({ "audit_retention_days": 30 }), wired_hub()).await;
    let err = SettingsService::default()
        .init(&ctx)
        .await
        .expect_err("a short retention");
    let message = err.to_string();
    assert!(
        message.contains("audit_retention_days") && message.contains("365"),
        "the message names the value and the floor: `{message}`"
    );
}

#[tokio::test]
async fn init_refuses_a_remote_binding_for_a_trait_bound_in_process() {
    // R1 publishes no remote contract for either SDK trait, so a deployment
    // asking for one would resolve to nothing. Better a boot failure.
    let db = crate::test_support::sqlite_provider().await;
    let ctx = GearCtx::new(
        SettingsService::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({
            "config": {},
            "clients": { "provides": { "settings_reader_client": {
                "transport": "rest", "endpoint": "http://elsewhere"
            } } },
        }))),
        wired_hub(),
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db((*db).clone());
    let err = SettingsService::default()
        .init(&ctx)
        .await
        .expect_err("a remote binding");
    assert!(
        err.to_string().contains("settings_reader_client"),
        "got `{err}`"
    );
}

#[tokio::test]
async fn init_refuses_a_step_up_window_wider_than_the_design_allows() {
    let ctx = context_with(
        json!({ "step_up": { "max_age_seconds": 3600 } }),
        wired_hub(),
    )
    .await;
    assert!(
        SettingsService::default().init(&ctx).await.is_err(),
        "a window above five minutes is not a deployment choice"
    );
}

#[tokio::test]
async fn init_refuses_a_key_the_schema_does_not_know() {
    // A mistyped key silently ignored would leave the operator believing they
    // had configured something they had not.
    let ctx = context_with(json!({ "cache_ttl_second": 5 }), wired_hub()).await;
    assert!(SettingsService::default().init(&ctx).await.is_err());
}

#[tokio::test]
async fn init_claims_no_registry_and_reads_one_as_soon_as_it_appears() {
    // The registry is consumed, not ordered before this gear: a client that is
    // not in the hub is an outage of the read that needed it, and the gear
    // that came up without one uses the one it finds later.
    let registry = published_registry();
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn credstore_sdk::CredStoreClientV2>(Arc::new(
        credstore_sdk::test_util::MockCredStoreClient::empty(),
    ));
    let ctx = context_with(json!({}), Arc::clone(&hub)).await;
    let gear = SettingsService::default();
    gear.init(&ctx).await.expect("init without a registry");

    let validator = gear.validator().expect("bound");
    let of_a_flag = || {
        validator.validate_value(
            crate::domain::validation::TypeReader::Service,
            settings_service_sdk::catalogue::BOOL_FLAG,
            &json!(true),
        )
    };
    let absent = of_a_flag().await;
    assert!(
        matches!(&absent, Err(crate::domain::error::DomainError::Unavailable { detail })
            if detail.contains("types registry")),
        "{absent:?}"
    );

    registry.install(&hub);
    assert!(of_a_flag().await.expect("judged").is_accepted());
}

#[tokio::test]
async fn init_refuses_to_start_without_the_credential_store() {
    // Secrets never live in this gear's rows, so a deployment without the store
    // could accept a secret setting and have nowhere to put its value.
    let hub = Arc::new(ClientHub::new());
    published_registry().install(&hub);
    let ctx = context_with(json!({}), hub).await;
    let err = SettingsService::default()
        .init(&ctx)
        .await
        .expect_err("no credential store");
    assert!(err.to_string().contains("credstore"), "got `{err}`");
}

#[tokio::test]
async fn init_declares_every_setting_a_gear_of_this_process_published_as_a_type() {
    // The setting is declared from the document its gear carries, so by the
    // time this gear is up a gear that reads one from its own `init` finds it.
    // The registry here holds no such type: it is not what is read.
    let (key, document) = published_setting(
        "cf.bss.pricing.default_timing.v1~",
        &json!({
            "type": "object",
            "required": ["timing"],
            "properties": {
                "timing": { "type": "string", "enum": ["advance", "arrears"], "default": "advance" }
            },
            "additionalProperties": false
        }),
    );
    let ctx = context_publishing(vec![document]).await;
    let gear = SettingsService::default();

    gear.init(&ctx).await.expect("init");

    let db = gear.db().expect("database");
    let conn = db.conn().expect("connection");
    let declared = crate::domain::declaration::DeclarationRepository::find_by_key(
        &crate::infra::storage::declaration_repo::DeclarationRepo,
        &conn,
        &toolkit_security::AccessScope::allow_all(),
        &key,
    )
    .await
    .expect("lookup")
    .expect("the published setting is declared");
    assert_eq!(declared.default_value, json!({ "timing": "advance" }));
    assert_eq!(declared.source, "module_contributed");
    assert!(gear.published().is_ok());
    assert!(gear.published_watch().is_ok());
}

#[tokio::test]
async fn init_does_not_ask_the_registry_for_its_setting_types() {
    // The comparison with the registry decides nothing about what is
    // declared, so init does not wait on it: a registry slow to list its
    // types would spend the time the runtime gives this gear to initialize.
    // The first comparison is the watch's, once the gear serves.
    let registry = published_registry();
    let ctx = context_with(json!({}), hub_over(&registry)).await;
    let gear = SettingsService::default();

    gear.init(&ctx).await.expect("init");

    assert_eq!(
        registry.calls(types_registry_sdk::testing_platform::Call::List),
        0
    );
    assert!(gear.published_watch().is_ok());
}

/// A registry whose list never comes back, counting how often it was asked.
struct NeverAnswers {
    asked: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl crate::domain::contribution::PublishedSettings for NeverAnswers {
    async fn list(
        &self,
    ) -> Result<Vec<crate::domain::contribution::PublishedSetting>, crate::domain::error::DomainError>
    {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::pending().await
    }
}

#[tokio::test]
async fn the_registry_watch_compares_at_once_and_ends_at_cancellation_mid_comparison() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let watch = crate::infra::process_published_settings::PublishedTypeWatch::new(
        Arc::new(NeverAnswers {
            asked: Arc::clone(&asked),
        }),
        Arc::new(
            crate::infra::process_published_settings::ProcessPublishedSettings::from_documents([]),
        ),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let watching = SettingsService::published_types_watched_until_cancelled(&watch, &cancel);
    tokio::pin!(watching);

    // The first comparison is made as the watch starts, not an interval in.
    let first = async {
        while asked.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            () = &mut watching => panic!("the watch ended on its own"),
            () = first => {}
        }
    })
    .await
    .expect("the registry is asked at once");

    // The registry is still silent: the watch ends all the same.
    cancel.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(5), watching)
        .await
        .expect("the watch ends while a comparison is in flight");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn init_declares_nothing_from_a_type_only_the_registry_holds() {
    // No gear of this process publishes it, so nothing says whose it is: the
    // registry takes a type under any name from any platform caller.
    let registry = published_registry();
    let (key, document) = published_setting(
        "cf.bss.pricing.default_timing.v1~",
        &json!({
            "type": "object",
            "properties": { "timing": { "type": "string", "default": "advance" } }
        }),
    );
    registry.seed(&key, document);
    let ctx = context_with(json!({}), hub_over(&registry)).await;
    let gear = SettingsService::default();

    gear.init(&ctx).await.expect("init");

    let db = gear.db().expect("database");
    let conn = db.conn().expect("connection");
    let declared = crate::domain::declaration::DeclarationRepository::find_by_key(
        &crate::infra::storage::declaration_repo::DeclarationRepo,
        &conn,
        &toolkit_security::AccessScope::allow_all(),
        &key,
    )
    .await
    .expect("lookup");
    assert!(declared.is_none(), "{declared:?}");
}

#[tokio::test]
async fn init_starts_over_a_published_type_that_makes_no_declaration() {
    // The type costs its own setting and is logged; the service, and every
    // other gear's settings, are not held up by it.
    let (key, document) = published_setting(
        "cf.bss.pricing.no_default.v1~",
        &json!({
            "type": "object",
            "required": ["timing"],
            "properties": { "timing": { "type": "string" } }
        }),
    );
    let (sound, sound_document) = published_setting(
        "cf.bss.pricing.default_timing.v1~",
        &json!({
            "type": "object",
            "properties": { "timing": { "type": "string", "default": "advance" } }
        }),
    );
    let ctx = context_publishing(vec![document, sound_document]).await;
    let gear = SettingsService::default();

    gear.init(&ctx).await.expect("init");

    let db = gear.db().expect("database");
    let conn = db.conn().expect("connection");
    let find = |key: String| {
        let conn = &conn;
        async move {
            crate::domain::declaration::DeclarationRepository::find_by_key(
                &crate::infra::storage::declaration_repo::DeclarationRepo,
                conn,
                &toolkit_security::AccessScope::allow_all(),
                &key,
            )
            .await
            .expect("lookup")
        }
    };
    assert!(find(key).await.is_none());
    assert!(find(sound).await.is_some());
}

// ── The REST capability ──────────────────────────────────────────────────────

#[tokio::test]
async fn the_rest_capability_registers_every_surface_the_gear_owns() {
    // The one check that the router the runtime mounts carries what the gear
    // built. The test harness registers the six families itself, so a family
    // wired in init but never merged here would be invisible everywhere else.
    let ctx = default_context().await;
    let gear = SettingsService::default();
    gear.init(&ctx).await.expect("init");

    let openapi = toolkit::api::OpenApiRegistryImpl::new();
    let router = gear
        .register_rest(&ctx, axum::Router::new(), &openapi)
        .expect("the capability registers");

    // The router the runtime would mount answers on a registered path. What it
    // answers is another layer's business — here it only must not be a 404.
    let mut request = axum::http::Request::builder()
        .method("GET")
        .uri("/settings-service/v1/categories")
        .body(axum::body::Body::empty())
        .expect("a well-formed request");
    request
        .extensions_mut()
        .insert(crate::test_support::context_for(Uuid::new_v4()));
    let answer = router.oneshot(request).await.expect("the router answers");
    assert_ne!(
        answer.status(),
        axum::http::StatusCode::NOT_FOUND,
        "the categories listing is mounted"
    );

    let operations: Vec<String> = openapi
        .operation_specs
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    let joined = operations.join("\n");
    // One operation per family, named the way the contract names it.
    for surface in [
        "GET:/settings-service/v1/categories",
        "GET:/settings-service/v1/declarations",
        "GET:/settings-service/v1/settings",
        "PUT:/settings-service/v1/settings/{key}/value",
        "POST:/settings-service/v1/settings/batch",
        "GET:/settings-service/v1/settings/{key}/permissions",
        "GET:/settings-service/v1/search",
    ] {
        assert!(
            joined.contains(surface),
            "`{surface}` is not among the registered operations:\n{joined}"
        );
    }
    for operation in &operations {
        let (_, path) = operation.split_once(':').expect("METHOD:path");
        assert!(
            path.starts_with("/settings-service/v1/"),
            "every route lives under this gear's own prefix: `{operation}`"
        );
    }
}

#[tokio::test]
async fn the_router_the_runtime_mounts_records_no_http_latency_histogram_of_its_own() {
    // REST latency is the host's `http.server.request.duration` by
    // `http.route`; a layer on the gear's router would record it a second
    // time. So a request through the router the gear registers — built as
    // the runtime builds it, bindings on the process meter included — lands
    // in no histogram but the two the gear owns: the reader boundary's and
    // the actor-name lookup's.
    //
    // A control observation on the process meter: an export with nothing in
    // it below would be this test reading nothing, not the gear recording
    // nothing.
    const CONTROL: &str = "test_control_duration_seconds";
    let exported = crate::test_support::ExportedMetrics::new();
    exported.install_global();
    opentelemetry::global::meter("settings-service")
        .f64_histogram(CONTROL)
        .build()
        .record(0.001, &[]);

    let ctx = default_context().await;
    let gear = SettingsService::default();
    gear.init(&ctx).await.expect("init");
    let openapi = toolkit::api::OpenApiRegistryImpl::new();
    let router = gear
        .register_rest(&ctx, axum::Router::new(), &openapi)
        .expect("the capability registers");

    // One request per route family, so a layer on any of them records. What
    // each answers is its handler's business — the test above pins that the
    // families are mounted.
    let tenant = Uuid::new_v4();
    for (method, uri) in [
        ("GET", "/settings-service/v1/categories".to_owned()),
        ("GET", "/settings-service/v1/declarations".to_owned()),
        ("GET", "/settings-service/v1/settings".to_owned()),
        ("POST", "/settings-service/v1/settings/batch".to_owned()),
        (
            "GET",
            format!("/settings-service/v1/settings/some.key/permissions?tenant={tenant}"),
        ),
        ("GET", "/settings-service/v1/search?q=x".to_owned()),
    ] {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(&uri)
            .body(axum::body::Body::empty())
            .expect("a well-formed request");
        request
            .extensions_mut()
            .insert(crate::test_support::context_for(tenant));
        router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
    }

    let histograms = exported.histogram_names();
    assert!(
        histograms.iter().any(|name| name == CONTROL),
        "the export is read: {histograms:?}"
    );
    let owned = [
        CONTROL,
        "settings_effective_read_duration_seconds",
        "settings_actor_name_lookup_duration_seconds",
    ];
    let stray: Vec<&String> = histograms
        .iter()
        .filter(|name| !owned.contains(&name.as_str()))
        .collect();
    assert!(
        stray.is_empty(),
        "a histogram the gear does not own: {stray:?}"
    );
}

#[tokio::test]
async fn the_rest_capability_refuses_before_init_and_names_what_is_missing() {
    // Mounting a router over half-built services would answer requests with a
    // panic per route instead of a startup failure.
    let ctx = default_context().await;
    let err = SettingsService::default()
        .register_rest(
            &ctx,
            axum::Router::new(),
            &toolkit::api::OpenApiRegistryImpl::new(),
        )
        .expect_err("nothing is built yet");
    assert!(
        err.to_string().contains("category service not initialized"),
        "got `{err}`"
    );
}

#[tokio::test]
async fn init_refuses_a_cache_ttl_wider_than_the_design_backstop_or_zero() {
    // Thirty seconds is the ceiling on how stale a replica may serve after a
    // missed invalidation; a deployment may tighten it, never widen it. A
    // zero would put every read on the database, like a cache of no entries.
    let ctx = context_with(json!({ "cache_ttl_seconds": 999_999 }), wired_hub()).await;
    let err = SettingsService::default()
        .init(&ctx)
        .await
        .expect_err("a wider backstop");
    let message = err.to_string();
    assert!(
        message.contains("cache_ttl_seconds") && message.contains("30"),
        "the message names the field and the ceiling: `{message}`"
    );

    let ctx = context_with(json!({ "cache_ttl_seconds": 0 }), wired_hub()).await;
    assert!(SettingsService::default().init(&ctx).await.is_err());

    let ctx = context_with(json!({ "cache_ttl_seconds": 5 }), wired_hub()).await;
    SettingsService::default()
        .init(&ctx)
        .await
        .expect("a shorter backstop is the deployment's to choose");
}

#[tokio::test]
async fn init_refuses_a_publish_timeout_of_zero_or_above_ten_without_a_broker_in_the_hub() {
    // The broadcast is bounded so a request never waits on the broker for
    // long; a zero would time every publish out and a long one would stall the
    // request. The hub holds no broker here, and init neither resolves nor
    // waits for one.
    for seconds in [0, 11] {
        let ctx = context_with(json!({ "publish_timeout_seconds": seconds }), wired_hub()).await;
        let err = SettingsService::default()
            .init(&ctx)
            .await
            .expect_err("outside 1..=10");
        let message = err.to_string();
        assert!(
            message.contains("publish_timeout_seconds") && message.contains("between 1 and 10"),
            "the message names the field and the bounds: `{message}`"
        );
    }

    let ctx = context_with(json!({ "publish_timeout_seconds": 10 }), wired_hub()).await;
    SettingsService::default()
        .init(&ctx)
        .await
        .expect("ten seconds is the ceiling, and init completes with no broker");
}

#[tokio::test]
async fn init_refuses_a_blank_step_up_pin() {
    // An empty issuer is a templating mistake that would refuse every
    // step-up-gated write at runtime; the boot is where it is caught.
    let ctx = context_with(json!({ "step_up": { "issuer": "" } }), wired_hub()).await;
    let err = SettingsService::default()
        .init(&ctx)
        .await
        .expect_err("a blank issuer");
    assert!(err.to_string().contains("step_up.issuer"), "got `{err}`");
}

#[tokio::test]
async fn a_retention_pass_prunes_what_is_past_its_horizon_and_nothing_younger() {
    // The pass the lifecycle runs once a day: records past the configured
    // default leave, a fresh record stays. `now` is passed in, so the test
    // moves the clock instead of waiting a year.
    use crate::audit::{ActorTenant, AuditOperation, AuditRecord, AuditSink as _};
    let db = crate::test_support::sqlite_provider().await;
    let tenant = uuid::Uuid::new_v4();
    {
        let conn = db.conn().expect("connection");
        crate::infra::storage::audit_store::AuditStore::default()
            .append(
                &conn,
                &toolkit_security::AccessScope::allow_all(),
                AuditRecord::new(
                    "k",
                    Some(tenant),
                    "admin",
                    ActorTenant::machine(),
                    AuditOperation::Change,
                    "req",
                ),
            )
            .await
            .expect("append");
    }
    let year = std::time::Duration::from_hours(365 * 24);
    let now = time::OffsetDateTime::now_utc();

    let live = tokio_util::sync::CancellationToken::new();
    let quiet = RecordingLifecycleMetrics::default();
    let batches = super::PruneBatches {
        size: 1_000,
        per_tick: 10,
    };
    assert_eq!(
        SettingsService::prune_once(&db, year, now, batches, &live, &quiet).await,
        0,
        "a fresh record stays"
    );
    assert_eq!(
        SettingsService::prune_once(
            &db,
            year,
            now + time::Duration::days(400),
            batches,
            &live,
            &quiet
        )
        .await,
        1,
        "past its horizon, it leaves"
    );
}

#[tokio::test]
async fn a_retention_pass_works_in_batches_up_to_its_cap_and_stops_when_cancelled() {
    use crate::audit::{ActorTenant, AuditOperation, AuditRecord, AuditSink as _};
    let db = crate::test_support::sqlite_provider().await;
    {
        let conn = db.conn().expect("connection");
        for i in 0..5 {
            crate::infra::storage::audit_store::AuditStore::default()
                .append(
                    &conn,
                    &toolkit_security::AccessScope::allow_all(),
                    AuditRecord::new(
                        "k",
                        None,
                        "admin",
                        ActorTenant::machine(),
                        AuditOperation::Change,
                        format!("r{i}"),
                    ),
                )
                .await
                .expect("append");
        }
    }
    let year = std::time::Duration::from_hours(365 * 24);
    let later = time::OffsetDateTime::now_utc() + time::Duration::days(400);
    let live = tokio_util::sync::CancellationToken::new();
    let quiet = RecordingLifecycleMetrics::default();

    // Batches of two, two batches a tick: four go now, the last one next tick.
    let capped = super::PruneBatches {
        size: 2,
        per_tick: 2,
    };
    assert_eq!(
        SettingsService::prune_once(&db, year, later, capped, &live, &quiet).await,
        4
    );
    assert_eq!(
        SettingsService::prune_once(&db, year, later, capped, &live, &quiet).await,
        1
    );
    assert_eq!(
        SettingsService::prune_once(&db, year, later, capped, &live, &quiet).await,
        0
    );

    // A lifecycle being stopped prunes nothing more.
    {
        let conn = db.conn().expect("connection");
        crate::infra::storage::audit_store::AuditStore::default()
            .append(
                &conn,
                &toolkit_security::AccessScope::allow_all(),
                AuditRecord::new(
                    "k",
                    None,
                    "admin",
                    ActorTenant::machine(),
                    AuditOperation::Change,
                    "late",
                ),
            )
            .await
            .expect("append");
    }
    let stopped = tokio_util::sync::CancellationToken::new();
    stopped.cancel();
    assert_eq!(
        SettingsService::prune_once(&db, year, later, capped, &stopped, &quiet).await,
        0
    );
}

#[tokio::test]
async fn a_review_pass_counts_the_flagged_overrides_by_source_and_says_zero_where_none() {
    // The pass the lifecycle runs once a minute. Every source is published
    // each time, zero included: a gauge that skipped a source with nothing
    // flagged would keep showing its last count after the fix.
    let h = crate::test_support::ResolutionHarness::new().await;
    let d = h
        .declare("proxy", "cascading", serde_json::json!(true))
        .await;
    h.set_flagged(d, h.tree.a, serde_json::json!("aggressive"))
        .await;
    h.set_flagged(d, h.tree.b, serde_json::json!("gentle"))
        .await;
    h.set(d, h.tree.root, serde_json::json!(false)).await;

    let metrics = RecordingLifecycleMetrics::default();
    SettingsService::review_once(&h.db, &metrics).await;
    assert_eq!(
        *metrics.review.lock().expect("lock"),
        vec![("admin_authored", 0), ("module_contributed", 2)],
        "the harness declares as a module; the unflagged row is not counted"
    );

    // An administrator's declaration with one flagged row is counted under
    // its own source, and the module's count is unchanged.
    let admin = {
        use crate::domain::declaration::{DeclarationDraft, DeclarationRepository as _};
        let conn = h.db.conn().expect("connection");
        crate::infra::storage::declaration_repo::DeclarationRepo
            .insert(
                &conn,
                &toolkit_security::AccessScope::allow_all(),
                DeclarationDraft {
                    key: "gts.cf.core.settings.setting_type.v1~acme.settings.network.retry.v1~"
                        .to_owned(),
                    leaf_slug: "retry".to_owned(),
                    value_type_id: crate::test_support::BOOL.to_owned(),
                    category_id: h.category_id(),
                    default_value: serde_json::json!(false),
                    scope_class: "cascading".to_owned(),
                    mode: "standard".to_owned(),
                    requires_step_up: false,
                    anonymous_exposable: false,
                    domain_affinity: None,
                    has_secret_trait: false,
                    data_classification: "public".to_owned(),
                    source: "admin_authored".to_owned(),
                    owner_module: None,
                    licence_feature: None,
                    display_name: None,
                    description: None,
                    created_by: "test".to_owned(),
                },
            )
            .await
            .expect("an admin declaration")
            .id
    };
    h.set_flagged(admin, h.tree.a, serde_json::json!("often"))
        .await;
    let metrics = RecordingLifecycleMetrics::default();
    SettingsService::review_once(&h.db, &metrics).await;
    assert_eq!(
        *metrics.review.lock().expect("lock"),
        vec![("admin_authored", 1), ("module_contributed", 2)]
    );
}

#[tokio::test]
async fn a_retention_pass_reports_its_outcome_so_a_failure_is_not_a_quiet_zero() {
    // A pass that pruned nothing and a pass that could not run both return
    // zero; only the metric tells them apart, which is what an alert needs.
    let year = std::time::Duration::from_hours(365 * 24);
    let live = tokio_util::sync::CancellationToken::new();
    let batches = super::PruneBatches {
        size: 10,
        per_tick: 1,
    };
    let now = time::OffsetDateTime::now_utc();

    let healthy = crate::test_support::sqlite_provider().await;
    let metrics = RecordingLifecycleMetrics::default();
    assert_eq!(
        SettingsService::prune_once(&healthy, year, now, batches, &live, &metrics).await,
        0
    );

    // A database without the audit table: the delete fails.
    let broken = toolkit_db::legacy::DBProvider::new(
        toolkit_db::connect_db(
            "sqlite::memory:",
            toolkit_db::ConnectOpts {
                max_conns: Some(1),
                min_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("an empty database"),
    );
    assert_eq!(
        SettingsService::prune_once(&broken, year, now, batches, &live, &metrics).await,
        0
    );

    assert_eq!(
        *metrics.retention.lock().expect("lock"),
        vec![("ok", 0), ("failed", 0)]
    );
}

#[tokio::test]
async fn a_failed_review_pass_publishes_nothing_so_the_gauge_keeps_its_last_values() {
    // All or nothing: a pass that cannot count every source records no source
    // at all, rather than zero for the ones it did not reach — a zero would
    // read as "the backlog was fixed".
    let broken = toolkit_db::legacy::DBProvider::new(
        toolkit_db::connect_db(
            "sqlite::memory:",
            toolkit_db::ConnectOpts {
                max_conns: Some(1),
                min_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("an empty database"),
    );
    let metrics = RecordingLifecycleMetrics::default();
    SettingsService::review_once(&broken, &metrics).await;
    assert!(metrics.review.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_retention_pass_writes_the_configured_retention_where_the_trigger_reads_it() {
    // The database's trigger refuses deleting a record younger than the
    // greater of the platform minimum and this row, so a deployment keeping
    // records two years is guarded for two years, not one.
    let db = crate::test_support::sqlite_provider().await;
    let live = tokio_util::sync::CancellationToken::new();
    let quiet = RecordingLifecycleMetrics::default();
    let batches = super::PruneBatches {
        size: 10,
        per_tick: 1,
    };
    let now = time::OffsetDateTime::now_utc();
    let recorded = || async {
        let conn = db.conn().expect("connection");
        crate::infra::storage::audit_store::AuditStore::default()
            .recorded_retention(&conn, &toolkit_security::AccessScope::allow_all())
            .await
            .expect("readable")
    };
    // Seeded by the migration at the minimum, so a pass only ever updates the
    // row: two replicas' first passes cannot race to insert it.
    assert_eq!(recorded().await, Some(365), "seeded before the first pass");

    let two_years = std::time::Duration::from_hours(730 * 24);
    SettingsService::prune_once(&db, two_years, now, batches, &live, &quiet).await;
    assert_eq!(recorded().await, Some(730));

    // A changed configuration is carried by the next pass.
    let year = std::time::Duration::from_hours(400 * 24);
    SettingsService::prune_once(&db, year, now, batches, &live, &quiet).await;
    assert_eq!(recorded().await, Some(400));
}

// ---- `settings_service_ready` and the inventory gauges.

/// A ready signal and the receiver that learns the lifecycle is running.
fn ready_pair() -> (
    toolkit::lifecycle::ReadySignal,
    tokio::sync::oneshot::Receiver<()>,
) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    (toolkit::lifecycle::ReadySignal::from_sender(tx), rx)
}

/// The lifecycle over a harness, running on its own task, with the recording
/// port it reports to.
struct RunningLifecycle {
    metrics: std::sync::Arc<RecordingLifecycleMetrics>,
    cancel: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

async fn start_lifecycle(h: &crate::test_support::ResolutionHarness) -> RunningLifecycle {
    use std::sync::Arc;
    let writes = crate::test_support::write_coordinator(
        h,
        Arc::new(crate::test_support::RecordingSecrets::default()),
        Arc::new(crate::test_support::RecordingPublisher::default()),
        Arc::new(crate::test_support::FixedStepUp::verified()),
    );
    let metrics = Arc::new(RecordingLifecycleMetrics::default());
    let cancel = tokio_util::sync::CancellationToken::new();
    let (ready, started) = ready_pair();
    let task = {
        let db = Arc::clone(&h.db);
        let metrics: Arc<dyn crate::domain::ports::LifecycleMetrics> = metrics.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            SettingsService::run_lifecycle(
                &writes,
                &db,
                std::time::Duration::from_hours(365 * 24),
                metrics,
                ready,
                &cancel,
            )
            .await;
        })
    };
    started.await.expect("the lifecycle signals it is running");
    RunningLifecycle {
        metrics,
        cancel,
        task,
    }
}

#[tokio::test]
async fn the_service_is_up_after_start_and_down_after_the_shutdown_signal() {
    let h = crate::test_support::ResolutionHarness::new().await;
    let running = start_lifecycle(&h).await;
    assert_eq!(
        *running.metrics.up.lock().expect("lock"),
        vec![true],
        "1 once the lifecycle is running"
    );

    running.cancel.cancel();
    running.task.await.expect("the lifecycle ends");
    assert_eq!(
        *running.metrics.up.lock().expect("lock"),
        vec![true, false],
        "0 once it is told to stop"
    );
}

#[tokio::test]
async fn the_review_tick_refreshes_the_inventory_gauges_beside_the_needs_review_gauge() {
    let h = crate::test_support::ResolutionHarness::new().await;
    h.declare("proxy", "cascading", serde_json::json!(true))
        .await;
    let running = start_lifecycle(&h).await;

    // The first tick of the interval fires at once: wait for the pass to land.
    for _ in 0..200 {
        if !running.metrics.review.lock().expect("lock").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // The inventory refresh rides the same tick, after the needs-review
    // pass, and the loop sees the cancel only between ticks: awaiting the
    // task below waits for the whole tick to land.
    running.cancel.cancel();
    running.task.await.expect("the lifecycle ends");

    assert!(
        !running.metrics.review.lock().expect("lock").is_empty(),
        "the needs-review gauge is refreshed on the tick"
    );
    // One tick published every zero-filled combination, the one declaration
    // counted where it sits.
    let mut declarations = Vec::new();
    for source in DeclarationSource::ALL {
        for status in DeclarationStatus::ALL {
            let count = u64::from(
                *source == DeclarationSource::ModuleContributed
                    && *status == DeclarationStatus::Active,
            );
            declarations.push((source.as_str(), status.as_str(), count));
        }
    }
    let mut values = Vec::new();
    for class in CLASSES {
        for kind in KINDS {
            values.push((class, kind, 0));
        }
    }
    let seen_declarations = running.metrics.declarations.lock().expect("lock").clone();
    let seen_values = running.metrics.values.lock().expect("lock").clone();
    assert_eq!(
        sorted(seen_declarations[..declarations.len()].to_vec()),
        sorted(declarations),
        "the declarations gauge: every source x status of the first tick, zero included"
    );
    assert_eq!(
        sorted(seen_values[..values.len()].to_vec()),
        sorted(values),
        "the values gauge: every scope_class x scope_kind of the first tick, zero included"
    );
}

#[tokio::test]
async fn every_review_tick_re_records_the_service_up_as_a_heartbeat() {
    let h = crate::test_support::ResolutionHarness::new().await;
    let writes = crate::test_support::write_coordinator(
        &h,
        std::sync::Arc::new(crate::test_support::RecordingSecrets::default()),
        std::sync::Arc::new(crate::test_support::RecordingPublisher::default()),
        std::sync::Arc::new(crate::test_support::FixedStepUp::verified()),
    );
    let metrics = RecordingLifecycleMetrics::default();
    for _ in 0..3 {
        SettingsService::review_tick(&writes, &h.db, &metrics).await;
    }
    assert_eq!(*metrics.up.lock().expect("lock"), vec![true; 3]);
}

#[tokio::test]
async fn the_lifecycle_records_one_up_at_the_start_one_per_tick_and_one_down_after_the_cancel() {
    let h = crate::test_support::ResolutionHarness::new().await;
    let running = start_lifecycle(&h).await;
    // The first tick of the review interval fires at once.
    for _ in 0..200 {
        if !running.metrics.review.lock().expect("lock").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    running.cancel.cancel();
    running.task.await.expect("the lifecycle ends");

    assert_eq!(
        running.metrics.review.lock().expect("lock").len(),
        DeclarationSource::ALL.len(),
        "one review tick ran: one count per source"
    );
    let up = running.metrics.up.lock().expect("lock").clone();
    assert_eq!(up, vec![true, true, false], "N + 1 ups, then one 0: {up:?}");
}

#[tokio::test]
async fn a_lifecycle_whose_task_is_aborted_still_records_the_service_down() {
    let h = crate::test_support::ResolutionHarness::new().await;
    let running = start_lifecycle(&h).await;
    running.task.abort();
    assert!(running.task.await.expect_err("aborted").is_cancelled());
    let up = running.metrics.up.lock().expect("lock").clone();
    assert_eq!(up.last(), Some(&false), "an abort publishes 0: {up:?}");
}

const CLASSES: [&str; 3] = ["global", "cascading", "local"];
const KINDS: [&str; 2] = ["platform", "tenant"];

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

#[tokio::test]
async fn an_empty_store_publishes_every_combination_with_a_zero() {
    let h = crate::test_support::ResolutionHarness::new().await;
    let metrics = RecordingLifecycleMetrics::default();

    SettingsService::inventory_once(&h.db, h.tree.root, &metrics).await;

    let mut declarations = Vec::new();
    for source in DeclarationSource::ALL {
        for status in DeclarationStatus::ALL {
            declarations.push((source.as_str(), status.as_str(), 0));
        }
    }
    assert_eq!(
        sorted(metrics.declarations.lock().expect("lock").clone()),
        sorted(declarations),
        "every source x status, zero included"
    );
    let mut values = Vec::new();
    for class in CLASSES {
        for kind in KINDS {
            values.push((class, kind, 0));
        }
    }
    assert_eq!(
        sorted(metrics.values.lock().expect("lock").clone()),
        sorted(values),
        "every scope_class x scope_kind, zero included"
    );
}

#[tokio::test]
async fn a_seeded_store_publishes_the_right_counts_by_source_status_class_and_kind() {
    use serde_json::json;
    let h = crate::test_support::ResolutionHarness::new().await;
    let t = &h.tree;
    let global = h.declare("flag", "global", json!(false)).await;
    let cascading = h.declare("proxy", "cascading", json!(false)).await;
    let local = h.declare("note", "local", json!(false)).await;
    let old = h.declare("old", "local", json!(false)).await;
    h.retire(old).await;
    {
        use crate::domain::declaration::{DeclarationDraft, DeclarationRepository as _};
        let conn = h.db.conn().expect("connection");
        crate::infra::storage::declaration_repo::DeclarationRepo
            .insert(
                &conn,
                &toolkit_security::AccessScope::allow_all(),
                DeclarationDraft {
                    key: "gts.cf.core.settings.setting_type.v1~acme.settings.network.retry.v1~"
                        .to_owned(),
                    leaf_slug: "retry".to_owned(),
                    value_type_id: crate::test_support::BOOL.to_owned(),
                    category_id: h.category_id(),
                    default_value: json!(false),
                    scope_class: "cascading".to_owned(),
                    mode: "standard".to_owned(),
                    requires_step_up: false,
                    anonymous_exposable: false,
                    domain_affinity: None,
                    has_secret_trait: false,
                    data_classification: "public".to_owned(),
                    source: "admin_authored".to_owned(),
                    owner_module: None,
                    licence_feature: None,
                    display_name: None,
                    description: None,
                    created_by: "test".to_owned(),
                },
            )
            .await
            .expect("an admin declaration");
    }
    h.set(global, t.root, json!(true)).await;
    h.set(cascading, t.root, json!(true)).await;
    h.set(cascading, t.a, json!(true)).await;
    h.set(cascading, t.b, json!(true)).await;
    h.set(local, t.a, json!(true)).await;
    let metrics = RecordingLifecycleMetrics::default();

    SettingsService::inventory_once(&h.db, t.root, &metrics).await;

    assert_eq!(
        sorted(metrics.declarations.lock().expect("lock").clone()),
        sorted(vec![
            ("admin_authored", "active", 1),
            ("admin_authored", "retired", 0),
            ("module_contributed", "active", 3),
            ("module_contributed", "retired", 1),
        ])
    );
    assert_eq!(
        sorted(metrics.values.lock().expect("lock").clone()),
        sorted(vec![
            ("global", "platform", 1),
            ("global", "tenant", 0),
            ("cascading", "platform", 1),
            ("cascading", "tenant", 2),
            ("local", "platform", 0),
            ("local", "tenant", 1),
        ])
    );
}

#[tokio::test]
async fn a_failed_inventory_refresh_publishes_nothing_so_the_gauges_keep_their_last_values() {
    // All or nothing, as for the needs-review pass: a refresh that cannot count
    // everything records no combination, rather than a zero for the ones it did
    // not reach.
    let broken = crate::test_support::schemaless_provider().await;
    let metrics = RecordingLifecycleMetrics::default();

    SettingsService::inventory_once(&broken, uuid::Uuid::new_v4(), &metrics).await;

    assert!(metrics.declarations.lock().expect("lock").is_empty());
    assert!(metrics.values.lock().expect("lock").is_empty());
}

/// The gear's publication manifest: what the runtime hands to the types
/// registry before any `init`. It merges the collectors of this crate and of
/// the SDK, so both the permission catalogue and the SDK's schemas are in it.
#[test]
fn the_publication_manifest_carries_the_catalogue_and_the_sdk_schemas() {
    use toolkit::gts_publication::GtsPublicationCapability as _;

    let gear = SettingsService::default();
    let manifest = gear
        .descriptor()
        .build_gts_manifest(&FixedConfig(serde_json::json!({ "config": {} })))
        .expect("the manifest builds");
    let ids: Vec<&str> = manifest.documents().iter().map(|(id, _)| id.id()).collect();

    let permissions = ids
        .iter()
        .filter(|id| id.starts_with("gts.cf.toolkit.authz.permission.v1~cf.core.settings."))
        .count();
    assert_eq!(permissions, crate::api::authz::Permission::ALL.len());
    for wanted in [
        settings_service_sdk::gts::SETTING_TYPE_BASE,
        settings_service_sdk::gts::DECLARATION_SCHEMA,
        settings_service_sdk::gts::VALUE_SCHEMA,
        settings_service_sdk::gts::CATEGORY_SCHEMA,
    ] {
        assert!(ids.contains(&wanted), "`{wanted}` is in the manifest");
    }
    for value_type in settings_service_sdk::catalogue::CATALOGUE {
        assert!(
            ids.contains(&value_type.id),
            "`{}` is in the manifest",
            value_type.id
        );
    }
}

/// The broker fills its specification cache only from the platform registry,
/// which admits what the gear's manifest carries: the two topics and the two
/// event types have to ride it, each type on its own topic and allowing the
/// activation subject type. A join or a publish on a topic missing here is
/// refused by the broker whatever the gear's grants.
#[test]
fn the_publication_manifest_carries_the_broker_topics_and_event_types() {
    use settings_service_sdk::gts::{
        ACTIVATION_SUBJECT_TYPE, ACTIVATION_TOPIC_ID, CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID,
        CHANGE_NOTIFICATION_EVENT_TYPE,
    };
    use toolkit::gts_publication::GtsPublicationCapability as _;

    let manifest = SettingsService::default()
        .descriptor()
        .build_gts_manifest(&FixedConfig(serde_json::json!({ "config": {} })))
        .expect("the manifest builds");
    let document = |id: &str| {
        let Some((_, document)) = manifest
            .documents()
            .iter()
            .find(|(declared, _)| declared.id() == id)
        else {
            panic!("`{id}` is in the manifest");
        };
        document.clone()
    };

    for topic in [CACHE_TOPIC_ID, ACTIVATION_TOPIC_ID] {
        assert_eq!(document(topic)["id"], topic);
    }
    for (event_type, topic) in [
        (CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID),
        (CHANGE_NOTIFICATION_EVENT_TYPE, ACTIVATION_TOPIC_ID),
    ] {
        let traits = &document(event_type)["x-gts-traits"];
        assert_eq!(traits["topic"], topic, "`{event_type}` names its topic");
        assert_eq!(
            traits["allowed_subject_types"],
            serde_json::json!([ACTIVATION_SUBJECT_TYPE]),
            "`{event_type}` allows the activation subject type"
        );
    }
}

/// A category an administrator named like the category segment of a type a
/// gear then publishes, under another key, costs that published setting
/// alone: it is not declared, and the Settings gear starts.
#[tokio::test]
async fn init_starts_when_an_admin_category_holds_the_name_of_a_published_types_category() {
    use crate::domain::category::{CategoryDraft, CategoryKey, CategoryRepository};
    use crate::infra::storage::category_repo::CategoryRepo;

    let (_key, document) = published_setting(
        "cf.bss.pricing.gateway.v1~",
        &json!({
            "type": "object",
            "properties": { "url": { "type": "string", "default": "https://pay.example" } }
        }),
    );
    let base = crate::test_support::ResolutionHarness::new().await;
    {
        // What `POST /categories` writes for key `payments`, name `pricing`.
        let conn = base.db.conn().expect("connection");
        CategoryRepo
            .insert(
                &conn,
                &toolkit_security::AccessScope::allow_all(),
                CategoryDraft {
                    key: CategoryKey::parse("payments").expect("key"),
                    name: "pricing".to_owned(),
                    description: None,
                    domain_affinity: None,
                    sort_order: 0,
                    icon: None,
                },
            )
            .await
            .expect("the administrator's category");
    }
    let ctx = GearCtx::new(
        SettingsService::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(ProcessConfig {
            settings: json!({ "config": {} }),
            fixture: json!({ "config": { "setting_types": [document] } }),
        }),
        wired_hub(),
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db((*base.db).clone());

    SettingsService::default()
        .init(&ctx)
        .await
        .expect("a published type whose category name is taken costs that setting, not the start");
}

/// A pass that could not run, for a reason an internal failure carries in its
/// diagnostic and not in its text.
struct FailedPass;

#[async_trait::async_trait]
impl crate::infra::contribution_client::PublishedSettingsPass for FailedPass {
    async fn run(
        &self,
    ) -> Result<
        settings_service_sdk::models::ReconcileResult,
        toolkit_canonical_errors::CanonicalError,
    > {
        Err(crate::domain::error::DomainError::Internal {
            diagnostic: "the declarations table is gone".to_owned(),
        }
        .into())
    }
}

#[tokio::test]
async fn a_start_the_published_pass_fails_says_what_failed() {
    // The text of an internal failure is the same for every cause. The line a
    // failed start leaves must name the gear and the cause.
    let error = SettingsService::declare_published(&FailedPass)
        .await
        .expect_err("the pass failed");
    let line = format!("{error:#}");
    assert!(line.contains("settings-service"), "{line}");
    assert!(line.contains("the declarations table is gone"), "{line}");
}

#[tokio::test]
async fn a_consumer_that_outlives_the_shutdown_bound_is_aborted() {
    // A task parked on a broker call that never answers: the stop returns once
    // the bound has passed, and the task is gone, not left running.
    struct Dropped(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = Dropped(std::sync::Arc::clone(&dropped));
    let stuck = tokio::spawn(async move {
        let _held = guard;
        std::future::pending::<()>().await;
    });
    let started = std::time::Instant::now();
    SettingsService::await_tasks(
        vec![super::ConsumerTask::new("test", stuck)],
        std::time::Duration::from_millis(50),
    )
    .await;
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    // `abort` takes effect at the task's next poll; give the runtime one.
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        "the task was aborted"
    );
}

#[tokio::test]
async fn a_consumer_that_ends_in_time_is_awaited_without_abort() {
    // The task is held at a gate, so the stop is seen to wait for it, and it
    // says so when it ran to its end: an abort would leave that unsaid.
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task = {
        let (gate, finished) = (
            std::sync::Arc::clone(&gate),
            std::sync::Arc::clone(&finished),
        );
        tokio::spawn(async move {
            gate.notified().await;
            // Past the gate and across one more suspension: what the group's
            // release is to the real consumer.
            tokio::task::yield_now().await;
            finished.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    };
    let mut stop = Box::pin(SettingsService::await_tasks(
        vec![super::ConsumerTask::new("test", task)],
        std::time::Duration::from_secs(5),
    ));

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut stop)
            .await
            .is_err(),
        "the stop waits while the task is still running"
    );
    assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));

    gate.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), stop)
        .await
        .expect("the stop returns once the task has ended, well inside its bound");
    assert!(
        finished.load(std::sync::atomic::Ordering::SeqCst),
        "the task ran to its end: it was awaited, not aborted"
    );
}

/// Wait, within a bound, for what an abort leaves behind: `abort` only asks,
/// and the task is gone — its guard dropped, its handle finished — at a later
/// poll, which no fixed pause is known to cover. A short sleep, not a yield,
/// between the checks: on a paused clock a task that keeps yielding stays
/// runnable, the clock never advances, and the bound would never fire.
async fn gone(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} within the bound"));
}

#[tokio::test(start_paused = true)]
async fn two_stalled_background_tasks_share_one_stop_deadline_and_are_both_aborted() {
    struct Dropped(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let flags: Vec<_> = (0..2)
        .map(|_| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)))
        .collect();
    let tasks: Vec<_> = flags
        .iter()
        .map(|flag| {
            let guard = Dropped(std::sync::Arc::clone(flag));
            super::ConsumerTask::new(
                "stalled",
                tokio::spawn(async move {
                    let _held = guard;
                    std::future::pending::<()>().await;
                }),
            )
        })
        .collect();
    // On the paused clock the wait is the timers' alone: one shared deadline
    // is exactly the bound, one each would be twice it.
    let bound = std::time::Duration::from_millis(200);
    let started = tokio::time::Instant::now();
    SettingsService::await_tasks(tasks, bound).await;
    assert_eq!(
        started.elapsed(),
        bound,
        "one shared deadline, not one each"
    );
    gone("both tasks were aborted", || {
        flags
            .iter()
            .all(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
    })
    .await;
}

#[tokio::test]
async fn a_task_that_ends_in_time_is_joined_while_its_stalled_neighbour_is_aborted() {
    let (buf, _guard) = crate::domain::activation::testing::capture();
    let quick = tokio::spawn(async {});
    let stuck = tokio::spawn(std::future::pending::<()>());
    let aborted = stuck.abort_handle();
    SettingsService::await_tasks(
        vec![
            super::ConsumerTask::new("quick", quick),
            super::ConsumerTask::new("stuck", stuck),
        ],
        std::time::Duration::from_millis(50),
    )
    .await;
    gone("the stalled task was aborted", || aborted.is_finished()).await;
    // Only the stalled task went through the cut-off: the quick one was
    // joined, so it was neither aborted nor warned about.
    let log = crate::domain::activation::testing::logged(&buf);
    let cut_off: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("outlived the shutdown bound"))
        .collect();
    assert_eq!(cut_off.len(), 1, "{log}");
    assert!(cut_off[0].contains("task=\"stuck\""), "{log}");
}

#[tokio::test]
async fn a_consumer_task_dropped_without_awaiting_is_aborted() {
    struct Dropped(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = Dropped(std::sync::Arc::clone(&dropped));
    let stuck = tokio::spawn(async move {
        let _held = guard;
        std::future::pending::<()>().await;
    });
    // Let the task start so the abort has a poll point to land on.
    tokio::task::yield_now().await;
    drop(super::ConsumerTask::new("test", stuck));
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        "the task was aborted by the guard's drop"
    );
}

#[tokio::test]
async fn init_refuses_a_zero_or_oversized_lock_budget_or_redelivery_interval() {
    // A zero budget would fail every mutation that meets another; a zero
    // interval would republish without pause; a value above the ceiling — an
    // hour, half a day — is no bound at all. Init refuses each, naming the
    // field.
    for (field, value) in [
        ("mutation_lock_wait_seconds", 0),
        ("redeliver_interval_seconds", 0),
        ("mutation_lock_wait_seconds", 3_601),
        ("redeliver_interval_seconds", 43_201),
    ] {
        let ctx = context_with(json!({ field: value }), wired_hub()).await;
        let err = SettingsService::default()
            .init(&ctx)
            .await
            .expect_err("out of bounds is refused");
        let message = err.to_string();
        assert!(
            message.contains(field) && message.contains("between 1 and"),
            "the message names the field and the bounds: `{message}`"
        );
    }
    let ctx = context_with(
        json!({ "mutation_lock_wait_seconds": 1, "redeliver_interval_seconds": 1 }),
        wired_hub(),
    )
    .await;
    SettingsService::default()
        .init(&ctx)
        .await
        .expect("one second is the floor");
}

#[tokio::test]
async fn init_refuses_a_report_timeout_below_two_intervals_or_above_a_day_and_binds_k() {
    for config in [
        json!({ "activation_report_timeout_seconds": 59 }),
        json!({ "activation_report_timeout_seconds": 86_401 }),
        json!({ "redeliver_interval_seconds": 400 }),
    ] {
        let ctx = context_with(config.clone(), wired_hub()).await;
        let err = SettingsService::default()
            .init(&ctx)
            .await
            .expect_err("out of bounds is refused");
        let message = err.to_string();
        assert!(
            message.contains("activation_report_timeout_seconds"),
            "{config}: the message names the field: `{message}`"
        );
    }
    let ctx = context_with(
        json!({ "redeliver_interval_seconds": 10, "activation_report_timeout_seconds": 95 }),
        wired_hub(),
    )
    .await;
    let gear = SettingsService::default();
    gear.init(&ctx)
        .await
        .expect("two intervals or more is accepted");
    assert_eq!(
        gear.notifier().expect("bound").silent_after(),
        10,
        "K = ceil(95 / 10)"
    );
}

#[tokio::test]
async fn init_binds_the_subscription_service_and_the_write_path_to_the_activation_state() {
    let ctx = default_context().await;
    let gear = SettingsService::default();
    assert!(gear.subscriptions().is_err(), "nothing before init");
    gear.init(&ctx).await.expect("init");
    assert!(gear.subscriptions().is_ok());
}

#[tokio::test]
async fn init_removes_the_stale_lock_markers_of_the_scan_lock_and_every_declared_key_on_sqlite() {
    use crate::domain::activation::KeyLocks;

    // A migrated database already holding one declared key.
    let harness = crate::test_support::ResolutionHarness::new().await;
    harness
        .declare(
            "flag",
            crate::domain::resolution::scope_class::CASCADING,
            json!(false),
        )
        .await;
    let key = harness.key("flag");
    // A crash left the markers behind: the holders are gone.
    let probe = crate::infra::mutation_lock::MutationLock::new(
        std::sync::Arc::clone(&harness.db),
        std::time::Duration::from_millis(30),
        std::sync::Arc::new(crate::domain::activation::testing::RecordingLockMetrics::default()),
    );
    for stale in [key.as_str(), crate::infra::mutation_lock::SCAN_LOCK_KEY] {
        std::mem::forget(probe.acquire(stale, None).await.expect("held, then lost"));
    }
    assert!(
        probe.acquire(key.as_str(), None).await.is_err(),
        "the marker blocks"
    );

    let ctx = GearCtx::new(
        SettingsService::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({ "config": {} }))),
        wired_hub(),
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db((*harness.db).clone());
    SettingsService::default().init(&ctx).await.expect("init");

    for key in [key.as_str(), crate::infra::mutation_lock::SCAN_LOCK_KEY] {
        let held = probe
            .acquire(key, None)
            .await
            .unwrap_or_else(|e| panic!("the marker of `{key}` was removed at init: {e:?}"));
        held.release().await;
    }
}

#[tokio::test]
async fn init_binds_the_notifier_and_the_recorder_and_refuses_them_before() {
    let ctx = default_context().await;
    let gear = SettingsService::default();
    assert!(gear.recorder().is_err(), "nothing before init");
    assert!(gear.notifier().is_err());
    gear.init(&ctx).await.expect("init");
    assert!(gear.recorder().is_ok());
    assert!(gear.notifier().is_ok());
    assert!(gear.notify_metrics().is_ok());
    // The delivery loop's interval is the configured `redeliver_interval_seconds`.
    assert_eq!(
        gear.notifier().expect("bound").interval(),
        std::time::Duration::from_secs(30)
    );
}

#[tokio::test]
async fn the_managed_lifecycle_runs_the_delivery_loop_beside_the_consumer_and_stops_it() {
    let inner = crate::test_support::ResolutionHarness::new().await;
    let secrets = std::sync::Arc::new(crate::test_support::RecordingSecrets::default());
    let gear = gear_with_writes(&inner, &secrets);
    let (buf, _guard) = crate::domain::activation::testing::capture();

    let cancel = tokio_util::sync::CancellationToken::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(SettingsService::serve(
        std::sync::Arc::clone(&gear),
        cancel.clone(),
        toolkit::lifecycle::ReadySignal::from_sender(tx),
    ));
    rx.await.expect("readiness is announced");
    cancel.cancel();
    serving
        .await
        .expect("the task joins")
        .expect("and returns cleanly");

    let log = crate::domain::activation::testing::logged(&buf);
    assert!(log.contains("activation delivery loop started"), "{log}");
    assert!(log.contains("activation delivery loop stopped"), "{log}");
    // ... and the cache invalidation consumer beside it.
    assert!(log.contains("cache invalidation consumer started"), "{log}");
    assert!(log.contains("cache invalidation consumer stopped"), "{log}");
    // ... and the domain event delivery.
    assert!(log.contains("domain event delivery started"), "{log}");
    assert!(log.contains("domain event delivery stopped"), "{log}");
}

#[tokio::test]
async fn the_gear_has_one_change_publisher_and_one_delivery_of_its_queue() {
    let inner = crate::test_support::ResolutionHarness::new().await;
    let secrets = std::sync::Arc::new(crate::test_support::RecordingSecrets::default());
    let gear = gear_with_writes(&inner, &secrets);
    // Every component queues on the same publisher, so the events of the
    // writer, the admin and the reconciler leave in the order they were raised.
    let first = gear.change_publisher().expect("initialized");
    let second = gear.change_publisher().expect("initialized");
    assert!(std::sync::Arc::ptr_eq(&first, &second));

    let cancel = tokio_util::sync::CancellationToken::new();
    let _running = gear.spawn_domain_events(&cancel).expect("the first start");
    let refusal = gear
        .spawn_domain_events(&cancel)
        .err()
        .expect("the queue has one delivery");
    assert!(refusal.to_string().contains("already started"));
}

#[tokio::test]
async fn an_uninitialized_gear_refuses_to_start_the_domain_event_delivery() {
    let gear = SettingsService::default();
    let refusal = gear
        .spawn_domain_events(&tokio_util::sync::CancellationToken::new())
        .err()
        .expect("no broker client to deliver with");
    assert!(refusal.to_string().contains("not initialized"));
}

#[tokio::test]
async fn an_uninitialized_gear_refuses_to_start_the_delivery_loop() {
    let gear = SettingsService::default();
    let refusal = gear
        .spawn_delivery(&tokio_util::sync::CancellationToken::new())
        .err()
        .expect("nothing to deliver with");
    assert!(refusal.to_string().contains("not initialized"));
}

// ---------------------------------------------------------------------------
// The end-of-request hook, as init wires it
// ---------------------------------------------------------------------------

/// A broker double that accepts and records every published event; the rest of
/// the broker API is refused.
mod recording_broker {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use event_broker_sdk::models::EventType;
    use event_broker_sdk::{
        Ack, ConsumerGroup, ConsumerGroupId, ConsumerGroupQuery, CreateConsumerGroupRequest,
        EventBrokerApi, EventBrokerError, EventV1, FrameStream, IngestOutcome, JoinRequest, Page,
        PartitionRange, ProducerCursors, ProducerId, ProducerMode, ResetScope, SeekPosition,
        SeekResult, Subscription, SubscriptionAssignment, SubscriptionId, Topic, TopicSegment,
    };
    use toolkit_security::SecurityContext;

    #[derive(Default)]
    pub struct RecordingBroker {
        pub published: Mutex<Vec<EventV1>>,
    }

    fn refused() -> EventBrokerError {
        EventBrokerError::Internal("not supported by the recording broker".to_owned())
    }

    #[async_trait]
    impl EventBrokerApi for RecordingBroker {
        async fn register_producer(
            &self,
            _: &SecurityContext,
            _: ProducerMode,
            _: &str,
        ) -> Result<ProducerId, EventBrokerError> {
            Err(refused())
        }
        async fn publish(
            &self,
            _ctx: &SecurityContext,
            event: &EventV1,
            _: Ack,
        ) -> Result<IngestOutcome, EventBrokerError> {
            self.published.lock().unwrap().push(event.clone());
            Ok(IngestOutcome::Accepted)
        }
        async fn publish_batch(
            &self,
            _: &SecurityContext,
            _: &[EventV1],
            _: Ack,
        ) -> Result<IngestOutcome, EventBrokerError> {
            Err(refused())
        }
        async fn get_producer_cursors(
            &self,
            _: &SecurityContext,
            _: ProducerId,
        ) -> Result<ProducerCursors, EventBrokerError> {
            Err(refused())
        }
        async fn reset_producer_chain(
            &self,
            _: &SecurityContext,
            _: ProducerId,
            _: ResetScope<'_>,
        ) -> Result<(), EventBrokerError> {
            Err(refused())
        }
        async fn create_consumer_group(
            &self,
            _: &SecurityContext,
            _: CreateConsumerGroupRequest,
        ) -> Result<ConsumerGroup, EventBrokerError> {
            Err(refused())
        }
        async fn get_consumer_group(
            &self,
            _: &SecurityContext,
            _: &ConsumerGroupId,
        ) -> Result<ConsumerGroup, EventBrokerError> {
            Err(refused())
        }
        async fn list_consumer_groups(
            &self,
            _: &SecurityContext,
            _: ConsumerGroupQuery,
        ) -> Result<Page<ConsumerGroup>, EventBrokerError> {
            Err(refused())
        }
        async fn delete_consumer_group(
            &self,
            _: &SecurityContext,
            _: &ConsumerGroupId,
        ) -> Result<(), EventBrokerError> {
            Err(refused())
        }
        async fn join(
            &self,
            _: &SecurityContext,
            _: JoinRequest,
        ) -> Result<SubscriptionAssignment, EventBrokerError> {
            Err(refused())
        }
        async fn get_subscription(
            &self,
            _: &SecurityContext,
            _: SubscriptionId,
        ) -> Result<Subscription, EventBrokerError> {
            Err(refused())
        }
        async fn list_subscriptions(
            &self,
            _: &SecurityContext,
        ) -> Result<Vec<Subscription>, EventBrokerError> {
            Err(refused())
        }
        async fn leave(
            &self,
            _: &SecurityContext,
            _: SubscriptionId,
        ) -> Result<(), EventBrokerError> {
            Err(refused())
        }
        async fn stream(
            &self,
            _: &SecurityContext,
            _: SubscriptionId,
        ) -> Result<FrameStream, EventBrokerError> {
            Err(refused())
        }
        async fn seek(
            &self,
            _: &SecurityContext,
            _: SubscriptionId,
            _: i64,
            _: &[SeekPosition],
        ) -> Result<Vec<SeekResult>, EventBrokerError> {
            Err(refused())
        }
        async fn list_topics(
            &self,
            _: &SecurityContext,
            _: event_broker_sdk::TopicQuery,
        ) -> Result<event_broker_sdk::Page<Topic>, EventBrokerError> {
            Err(refused())
        }
        async fn list_topic_segments(
            &self,
            _: &SecurityContext,
            _: &str,
            _: u32,
            _: PartitionRange,
        ) -> Result<TopicSegment, EventBrokerError> {
            Err(refused())
        }
        async fn list_event_types(
            &self,
            _: &SecurityContext,
            _: event_broker_sdk::EventTypeQuery,
        ) -> Result<event_broker_sdk::Page<EventType>, EventBrokerError> {
            Err(refused())
        }
    }
}

/// A tenant resolver that names one root and answers nothing else.
struct RootOnly(uuid::Uuid);

#[async_trait::async_trait]
impl tenant_resolver_sdk::TenantResolverClient for RootOnly {
    async fn get_tenant(
        &self,
        _: &toolkit_security::SecurityContext,
        _: tenant_resolver_sdk::TenantId,
    ) -> Result<tenant_resolver_sdk::TenantInfo, tenant_resolver_sdk::TenantResolverError> {
        unreachable!("not exercised")
    }

    async fn get_root_tenant(
        &self,
        _: &toolkit_security::SecurityContext,
    ) -> Result<tenant_resolver_sdk::TenantInfo, tenant_resolver_sdk::TenantResolverError> {
        Ok(tenant_resolver_sdk::TenantInfo {
            id: tenant_resolver_sdk::TenantId(self.0),
            name: "root".to_owned(),
            status: tenant_resolver_sdk::TenantStatus::Active,
            tenant_type: None,
            parent_id: None,
            self_managed: false,
        })
    }

    async fn get_tenants(
        &self,
        _: &toolkit_security::SecurityContext,
        _: &[tenant_resolver_sdk::TenantId],
        _: &tenant_resolver_sdk::GetTenantsOptions,
    ) -> Result<Vec<tenant_resolver_sdk::TenantInfo>, tenant_resolver_sdk::TenantResolverError>
    {
        unreachable!("not exercised")
    }

    async fn get_ancestors(
        &self,
        _: &toolkit_security::SecurityContext,
        _: tenant_resolver_sdk::TenantId,
        _: &tenant_resolver_sdk::GetAncestorsOptions,
    ) -> Result<tenant_resolver_sdk::GetAncestorsResponse, tenant_resolver_sdk::TenantResolverError>
    {
        unreachable!("not exercised")
    }

    async fn get_descendants(
        &self,
        _: &toolkit_security::SecurityContext,
        _: tenant_resolver_sdk::TenantId,
        _: &tenant_resolver_sdk::GetDescendantsOptions,
    ) -> Result<tenant_resolver_sdk::GetDescendantsResponse, tenant_resolver_sdk::TenantResolverError>
    {
        unreachable!("not exercised")
    }

    async fn is_ancestor(
        &self,
        _: &toolkit_security::SecurityContext,
        _: tenant_resolver_sdk::TenantId,
        _: tenant_resolver_sdk::TenantId,
        _: &tenant_resolver_sdk::IsAncestorOptions,
    ) -> Result<bool, tenant_resolver_sdk::TenantResolverError> {
        unreachable!("not exercised")
    }
}

/// The `cache_invalidate` events a recording broker holds, as the key lists
/// they name, under the tenants they were published for.
fn cache_invalidations(
    broker: &recording_broker::RecordingBroker,
) -> Vec<(uuid::Uuid, Vec<String>)> {
    broker
        .published
        .lock()
        .expect("published")
        .iter()
        .filter(|e| *e.event_type() == settings_service_sdk::gts::CACHE_INVALIDATE_EVENT_TYPE)
        .map(|e| {
            let body: crate::infra::event_schemas::CacheInvalidation =
                serde_json::from_value(e.data().cloned().expect("a body")).expect("a body");
            (e.subject_tenant(), body.changed_keys)
        })
        .collect()
}

#[tokio::test]
async fn init_wires_the_end_of_request_hook_into_the_declaration_admin_and_the_contribution_client()
{
    use settings_service_sdk::api::SettingsContributionClient;

    // Two contributed declarations already stored, owned by the harness's module.
    let harness = crate::test_support::ResolutionHarness::new().await;
    for name in ["one", "two"] {
        harness
            .declare(
                name,
                crate::domain::resolution::scope_class::CASCADING,
                json!(false),
            )
            .await;
    }
    let root = Uuid::from_u128(0xa0);
    let broker = Arc::new(recording_broker::RecordingBroker::default());
    let hub = wired_hub();
    hub.register::<dyn event_broker_sdk::EventBrokerApi>(
        Arc::clone(&broker) as Arc<dyn event_broker_sdk::EventBrokerApi>
    );
    hub.register::<dyn tenant_resolver_sdk::TenantResolverClient>(Arc::new(RootOnly(root)));
    let ctx = GearCtx::new(
        SettingsService::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({ "config": {} }))),
        Arc::clone(&hub),
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db((*harness.db).clone());
    let gear = SettingsService::default();
    gear.init(&ctx).await.expect("init");
    // What `serve` does beside the consumer: learn the root, so the request
    // path may publish.
    assert!(
        gear.event_broker()
            .expect("bound")
            .resolve_once(&tokio_util::sync::CancellationToken::new())
            .await,
        "the broker is resolved"
    );
    assert!(cache_invalidations(&broker).is_empty(), "nothing yet");

    // A contribution reconcile through the client init put in the hub.
    let client = hub
        .get::<dyn SettingsContributionClient>()
        .expect("the contribution client");
    let retired = client
        .retire_declarations(
            &toolkit_security::SecurityContext::anonymous(),
            "test".to_owned(),
            vec![harness.key("one")],
        )
        .await
        .expect("retired");
    assert_eq!(retired.retired, 1);
    assert_eq!(
        cache_invalidations(&broker),
        vec![(root, vec![harness.key("one").to_string()])],
        "one cache_invalidate under the root tenant for the reconcile"
    );

    // A declaration retire's end-of-request step, on the admin init built.
    let admin = gear.declaration_admin.get().expect("the declaration admin");
    admin
        .after_retire(harness.key("two").as_str(), true, "req-1", "admin")
        .await;
    assert_eq!(
        cache_invalidations(&broker),
        vec![
            (root, vec![harness.key("one").to_string()]),
            (root, vec![harness.key("two").to_string()]),
        ],
        "and one for the declaration retire, under the root tenant"
    );
}

/// A subscription's re-read outlives the credential of the context it carries,
/// so its value type is read as this service; a consumer's own read is made as
/// that consumer. Both readers are init's, and only it can mix them up.
#[tokio::test]
async fn init_gives_the_activation_client_a_reader_of_its_own() {
    use settings_service_sdk::api::SettingsReaderClient;
    use settings_service_sdk::models::GetEffectiveRequest;
    use types_registry_sdk::testing_platform::Call;

    let harness = crate::test_support::ResolutionHarness::new().await;
    harness
        .declare(
            "one",
            crate::domain::resolution::scope_class::LOCAL,
            json!(false),
        )
        .await;
    let (key, root) = (harness.key("one"), harness.tree.root);
    let registry = published_registry();
    let hub = hub_over(&registry);
    hub.register::<dyn tenant_resolver_sdk::TenantResolverClient>(Arc::new(RootOnly(root)));
    let ctx = GearCtx::new(
        SettingsService::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({ "config": {} }))),
        Arc::clone(&hub),
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db((*harness.db).clone());
    let gear = SettingsService::default();
    gear.init(&ctx).await.expect("init");
    let caller = toolkit_security::SecurityContext::anonymous();
    // How many reads the registry has answered: the service's, the callers'.
    let reads = || {
        (
            registry.platform_calls(Call::BatchGet),
            registry.caller_contexts(Call::BatchGet).len(),
        )
    };

    let before = reads();
    gear.activations()
        .expect("bound")
        .deps()
        .read_fresh(&caller, &key, root)
        .await
        .expect("re-read");
    let after = reads();
    assert!(after.0 > before.0, "read as the service");
    assert_eq!(after.1, before.1, "and never as the subscriber");

    hub.get::<dyn SettingsReaderClient>()
        .expect("the reader")
        .get_effective(
            &caller,
            GetEffectiveRequest::new(key, format!("/tenants/{root}")).fresh(),
        )
        .await
        .expect("read");
    let consumers = reads();
    assert_eq!(consumers.0, after.0, "never as the service");
    assert!(consumers.1 > after.1, "read as the consumer");
}

/// A declaration made at init is raised before the gear serves, and so before
/// anything knows the root tenant the declaration events are published under.
/// It is not lost: it waits for the delivery task, and with a broker in the
/// hub its `declaration_registered` is published once the gear serves. An
/// unchanged later pass would not raise it again.
#[tokio::test]
async fn a_declaration_registered_at_init_is_published_once_the_gear_serves() {
    let (key, document) = published_setting(
        "cf.bss.pricing.announced_timing.v1~",
        &json!({
            "type": "object",
            "required": ["timing"],
            "properties": {
                "timing": { "type": "string", "enum": ["advance", "arrears"], "default": "advance" }
            },
            "additionalProperties": false
        }),
    );
    let root = Uuid::from_u128(0xa0);
    let broker = Arc::new(recording_broker::RecordingBroker::default());
    let hub = wired_hub();
    hub.register::<dyn event_broker_sdk::EventBrokerApi>(
        Arc::clone(&broker) as Arc<dyn event_broker_sdk::EventBrokerApi>
    );
    hub.register::<dyn tenant_resolver_sdk::TenantResolverClient>(Arc::new(RootOnly(root)));
    let db = crate::test_support::sqlite_provider().await;
    let ctx = GearCtx::new(
        SettingsService::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(ProcessConfig {
            settings: json!({ "config": {} }),
            fixture: json!({ "config": { "setting_types": [document] } }),
        }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db((*db).clone());
    let gear = Arc::new(SettingsService::default());
    gear.init(&ctx).await.expect("init");
    let registered = || -> Vec<event_broker_sdk::EventV1> {
        broker
            .published
            .lock()
            .expect("published")
            .iter()
            .filter(|e| {
                *e.event_type() == settings_service_sdk::gts::DECLARATION_REGISTERED_EVENT_TYPE
            })
            .cloned()
            .collect()
    };
    assert!(registered().is_empty(), "nothing is published at init");

    let cancel = tokio_util::sync::CancellationToken::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(SettingsService::serve(
        Arc::clone(&gear),
        cancel.clone(),
        toolkit::lifecycle::ReadySignal::from_sender(tx),
    ));
    rx.await.expect("readiness is announced");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while registered().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the declaration made at init is announced once the gear serves");
    cancel.cancel();
    serving
        .await
        .expect("the task joins")
        .expect("and returns cleanly");

    let events = registered();
    let [event] = events.as_slice() else {
        panic!("one registration expected, got {}", events.len());
    };
    assert_eq!(event.subject(), key);
    assert_eq!(event.subject_tenant(), root);
    assert_eq!(
        event.data().expect("a body")["key"],
        Value::String(key.clone())
    );
}

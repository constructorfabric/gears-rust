use std::sync::Arc;

use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};

use super::ClickHouseUsageCollectorPlugin;

/// Minimal [`ConfigProvider`] serving one fixed gear-config JSON.
///
/// `config_expanded_or_default` reads the gear node's `config` sub-object, so
/// the value must be shaped `{ "config": { ... } }`.
struct StaticConfig(serde_json::Value);

impl ConfigProvider for StaticConfig {
    fn get_gear_config(&self, _gear_name: &str) -> Option<&serde_json::Value> {
        Some(&self.0)
    }
}

/// A gear context over `provider` carrying the manifest the runtime admits
/// from it before `init`.
fn admitted_ctx(provider: Arc<StaticConfig>, id: u128, cancel: CancellationToken) -> GearCtx {
    let manifest = ClickHouseUsageCollectorPlugin
        .descriptor()
        .build_gts_manifest(provider.as_ref())
        .expect("manifest");
    GearCtx::new(
        "clickhouse-usage-collector-plugin",
        Uuid::from_u128(id),
        provider,
        Arc::new(ClientHub::default()),
        cancel,
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest))
}

/// Install a rustls `CryptoProvider` for this test process.
///
/// Only needed by tests that let `init` reach step A: `build_client` fails
/// closed when no provider is installed (see `pool.rs::new_base_client`), and
/// in production `toolkit::bootstrap::init_procedure` installs one before any
/// `Gear::init` runs. Tests that assert on a *config* rejection never get that
/// far and do not need it.
///
/// Must not be hoisted into a shared once-per-process fixture: under
/// `cargo nextest` each test is its own process, so the install has to happen
/// in the test that depends on it rather than being inherited from whichever
/// test happened to run first. That in-process ordering dependency is exactly
/// what made this a latent `cargo test` pass and a `make test-fips` failure.
///
/// Idempotent and race-safe: `install_default` is backed by a process-wide
/// `OnceLock`, so a second call returns `Err` and is deliberately dropped.
/// `drop` rather than `let _ =` satisfies `clippy::let_underscore_must_use`.
fn install_test_crypto_provider() {
    drop(toolkit_security::tls::configured_provider().install_default());
}

#[tokio::test]
async fn init_rejects_empty_database_url() {
    let provider = Arc::new(StaticConfig(json!({
        "config": {}
    })));

    let ctx = GearCtx::new(
        "clickhouse-usage-collector-plugin",
        Uuid::from_u128(1),
        provider,
        Arc::new(ClientHub::default()),
        CancellationToken::new(),
    );

    let err = ClickHouseUsageCollectorPlugin
        .init(&ctx)
        .await
        .expect_err("empty database_url must be rejected before any ClickHouse I/O");

    assert!(
        err.to_string().contains("database_url"),
        "expected database_url validation error, got: {err}"
    );
}

#[tokio::test]
async fn init_rejects_plaintext_http_database_url_without_override() {
    let provider = Arc::new(StaticConfig(json!({
        "config": {
            "database_url": "http://user:pass@ch:8123/usage"
        }
    })));

    let ctx = GearCtx::new(
        "clickhouse-usage-collector-plugin",
        Uuid::from_u128(4),
        provider,
        Arc::new(ClientHub::default()),
        CancellationToken::new(),
    );

    let err = ClickHouseUsageCollectorPlugin
        .init(&ctx)
        .await
        .expect_err("plaintext http:// database_url must be rejected without an explicit override");

    assert!(
        err.to_string().contains("allow_insecure_http"),
        "expected an allow_insecure_http validation error, got: {err}"
    );
}

/// An already-cancelled token must abort `init` before any startup I/O.
///
/// `cfg.validate()` runs before the cancel race, so the config must be valid
/// (`https://` keeps `allow_insecure_http` out of it); the backend is never
/// dialed. No crypto provider is installed on purpose: the biased `select!`
/// short-circuits before step A, so `build_client` never runs — had it run,
/// `init` would fail with a crypto-provider error instead of the cancellation.
#[tokio::test]
async fn init_aborts_before_startup_io_when_already_cancelled() {
    let provider = Arc::new(StaticConfig(json!({
        "config": {
            "database_url": "https://user:pass@127.0.0.1:1/usage"
        }
    })));

    let cancel = CancellationToken::new();
    cancel.cancel();

    let ctx = admitted_ctx(provider, 10, cancel);

    let err = ClickHouseUsageCollectorPlugin
        .init(&ctx)
        .await
        .expect_err("a cancelled token must abort init before any startup I/O");

    assert!(
        err.to_string().contains("init cancelled during shutdown"),
        "unexpected error: {err}"
    );
}

/// A config that validates but names a backend nothing answers on must fail
/// `init` at the migration step rather than reporting the gear ready.
///
/// `init` publishes the readiness gauge as 0 *before* any startup I/O and
/// flips it to 1 only after the whole sequence, so a plugin that could not
/// migrate must never reach that flip. This pins the failure to step B: the
/// error is the migration's own, not a config rejection, which is what proves
/// validation passed and the startup sequence actually ran.
///
/// `https://` keeps `allow_insecure_http` out of it; port 1 is reserved and
/// never bound, so the connection is refused immediately rather than hanging
/// out the 35s client deadline.
#[tokio::test]
async fn init_fails_at_the_migration_step_when_the_backend_is_unreachable() {
    let provider = Arc::new(StaticConfig(json!({
        "config": {
            "database_url": "https://user:pass@127.0.0.1:1/usage"
        }
    })));

    let ctx = admitted_ctx(provider, 7, CancellationToken::new());

    // Step A (build_client) needs an installed provider, or `init` fails there
    // and never reaches the migration this test is about.
    install_test_crypto_provider();

    let err = ClickHouseUsageCollectorPlugin
        .init(&ctx)
        .await
        .expect_err("init must not report success when the schema migration cannot run");

    let msg = format!("{err:#}");
    assert!(
        msg.contains("probing the migration tracking table"),
        "the failure must come from the migration step, not from config validation, \
         got: {msg}"
    );
}

// ── The full init sequence against a mocked ClickHouse ──────────────────────
//
// `database_url` points at a `clickhouse::test::Mock`: `build_client` runs
// unchanged, and the mock answers the startup statements in the order `init`
// sends them (an extra or a missing request fails the test). The context
// carries the manifest the runtime admits before `init`; no registry client is
// in the `ClientHub`.

mod mocked {
    use std::sync::Arc;
    use std::time::Duration;

    use clickhouse::test::Mock;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use toolkit::client_hub::ClientScope;
    use toolkit::gts::PluginV1;
    use toolkit::gts_publication::GtsPublicationCapability as _;
    use usage_collector_sdk::{UsageCollectorPluginSpecV1, UsageCollectorPluginV1};
    use uuid::Uuid;

    use toolkit::{ClientHub, Gear, GearCtx};

    use super::super::{ClickHouseUsageCollectorPlugin, INSTANCE_SUFFIX};
    use super::{StaticConfig, install_test_crypto_provider};
    use crate::config::ClickHousePluginConfig;
    use crate::infra::storage::migrator::migration_names;
    use crate::infra::storage::test_mock::{create_sql, fail, rows, ttl, valid_cluster_probes};

    const RETENTION: u64 = 31_536_000;

    fn hub() -> Arc<ClientHub> {
        Arc::new(ClientHub::default())
    }

    /// The plugin's configuration over `database_url` with `extra` merged in.
    fn config(database_url: &str, extra: &serde_json::Value) -> StaticConfig {
        let mut config = json!({
            "database_url": database_url,
            "allow_insecure_http": true,
            "retention_period_secs": RETENTION,
        });
        if let (Some(config), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
            config.extend(extra.clone());
        }
        StaticConfig(json!({ "config": config }))
    }

    /// A gear context over `database_url` with `extra` merged into the config,
    /// carrying the manifest the runtime admits from that same configuration.
    fn ctx(
        database_url: &str,
        extra: &serde_json::Value,
        hub: Arc<ClientHub>,
        cancel: CancellationToken,
    ) -> GearCtx {
        let manifest = ClickHouseUsageCollectorPlugin
            .descriptor()
            .build_gts_manifest(&config(database_url, extra))
            .expect("manifest");
        unadmitted_ctx(database_url, extra, hub, cancel)
            .with_gts_publication_manifest_for_test(Arc::new(manifest))
    }

    /// A gear context with no admitted manifest attached.
    fn unadmitted_ctx(
        database_url: &str,
        extra: &serde_json::Value,
        hub: Arc<ClientHub>,
        cancel: CancellationToken,
    ) -> GearCtx {
        GearCtx::new(
            "clickhouse-usage-collector-plugin",
            Uuid::from_u128(20),
            Arc::new(config(database_url, extra)),
            hub,
            cancel,
        )
    }

    /// A cluster config `init` accepts; `async_insert` is refused with one.
    fn cluster(manage_schema: bool) -> serde_json::Value {
        json!({
            "async_insert": false,
            "cluster": { "name": "uc", "manage_schema": manage_schema },
        })
    }

    /// The scope `init` registers the adapter under, for the default vendor
    /// and priority.
    fn adapter_scope() -> ClientScope {
        let cfg = ClickHousePluginConfig::default();
        let (instance_id, _) = PluginV1::<UsageCollectorPluginSpecV1>::build_registration(
            INSTANCE_SUFFIX,
            cfg.vendor,
            cfg.priority,
        )
        .expect("the registration payload builds");
        ClientScope::gts_id(&instance_id)
    }

    /// An up-to-date single-node schema: the tracker exists, every step is
    /// recorded, and the TTL already matches.
    fn up_to_date_single_node(mock: &Mock) {
        rows(mock, [1_u64]);
        rows(mock, migration_names().into_iter().map(str::to_owned));
        rows(mock, [create_sql(&ttl(RETENTION), None)]);
    }

    /// The runtime publishes exactly the configured instance, before `init`.
    #[test]
    fn the_manifest_is_the_configured_instance() {
        let manifest = ClickHouseUsageCollectorPlugin
            .descriptor()
            .build_gts_manifest(&config(
                "http://127.0.0.1:1",
                &json!({ "vendor": "acme", "priority": 7 }),
            ))
            .expect("manifest");
        let (id, expected) =
            PluginV1::<UsageCollectorPluginSpecV1>::build_registration(INSTANCE_SUFFIX, "acme", 7)
                .expect("instance");
        assert_eq!(
            manifest.documents(),
            [(
                types_registry_sdk::GtsId::try_new(id.as_ref()).expect("id"),
                expected
            )]
        );
    }

    /// An invalid configuration fails the publication, so nothing reaches the
    /// registry.
    #[test]
    fn an_invalid_config_fails_the_manifest() {
        ClickHouseUsageCollectorPlugin
            .descriptor()
            .build_gts_manifest(&config("", &json!({})))
            .expect_err("an invalid configuration must not be published");
    }

    #[tokio::test]
    async fn init_on_a_single_node_registers_the_adapter() {
        install_test_crypto_provider();
        let mock = Mock::new();
        up_to_date_single_node(&mock);
        let hub = hub();
        let cancel = CancellationToken::new();

        ClickHouseUsageCollectorPlugin
            .init(&ctx(
                mock.url(),
                &json!({}),
                Arc::clone(&hub),
                cancel.clone(),
            ))
            .await
            .expect("init succeeds on an up-to-date schema");

        assert!(
            hub.try_get_scoped::<dyn UsageCollectorPluginV1>(&adapter_scope())
                .is_some(),
            "the storage adapter is resolvable by its GTS instance id"
        );
        // Shutdown: the readiness watcher clears the gauge and exits.
        cancel.cancel();
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn init_on_an_operator_provisioned_cluster_only_validates_it() {
        install_test_crypto_provider();
        let mock = Mock::new();
        valid_cluster_probes(&mock, 2, RETENTION);

        ClickHouseUsageCollectorPlugin
            .init(&ctx(
                mock.url(),
                &cluster(false),
                hub(),
                CancellationToken::new(),
            ))
            .await
            .expect("init succeeds on a usable cluster schema");
    }

    /// Managed: migrations and the TTL reconcile `ON CLUSTER`, then the same
    /// validation gate.
    #[tokio::test]
    async fn init_on_a_managed_cluster_migrates_then_validates() {
        install_test_crypto_provider();
        let mock = Mock::new();
        rows(&mock, [1_u64]);
        rows(&mock, migration_names().into_iter().map(str::to_owned));
        rows(&mock, [create_sql(&ttl(RETENTION), None)]);
        valid_cluster_probes(&mock, 2, RETENTION);

        ClickHouseUsageCollectorPlugin
            .init(&ctx(
                mock.url(),
                &cluster(true),
                hub(),
                CancellationToken::new(),
            ))
            .await
            .expect("init succeeds on a managed cluster");
    }

    #[tokio::test]
    async fn init_fails_when_the_retention_ttl_cannot_be_reconciled() {
        install_test_crypto_provider();
        let mock = Mock::new();
        rows(&mock, [1_u64]);
        rows(&mock, migration_names().into_iter().map(str::to_owned));
        fail(&mock);
        let hub = hub();

        let err = ClickHouseUsageCollectorPlugin
            .init(&ctx(
                mock.url(),
                &json!({}),
                Arc::clone(&hub),
                CancellationToken::new(),
            ))
            .await
            .expect_err("an unreconciled TTL fails init");

        assert!(format!("{err:#}").contains("create_table_query"), "{err:#}");
        assert!(
            hub.try_get_scoped::<dyn UsageCollectorPluginV1>(&adapter_scope())
                .is_none(),
            "a plugin that failed provisioning must not expose its adapter, \
             though its instance was admitted"
        );
    }

    #[tokio::test]
    async fn init_fails_on_an_unusable_cluster_schema() {
        install_test_crypto_provider();
        let mock = Mock::new();
        rows(&mock, ["db".to_owned()]);
        rows(&mock, [(0_u64, 0_u64)]);

        let err = ClickHouseUsageCollectorPlugin
            .init(&ctx(
                mock.url(),
                &cluster(false),
                hub(),
                CancellationToken::new(),
            ))
            .await
            .expect_err("an undeclared cluster fails init");

        assert!(
            format!("{err:#}").contains("is not declared in system.clusters"),
            "{err:#}"
        );
    }

    /// The runtime admits the instance before `init`; without the admitted
    /// manifest there is nothing to bind, and `init` fails before any startup
    /// I/O (the mock expects no request).
    #[tokio::test]
    async fn init_fails_without_an_admitted_manifest() {
        install_test_crypto_provider();
        let mock = Mock::new();
        let hub = hub();

        let err = ClickHouseUsageCollectorPlugin
            .init(&unadmitted_ctx(
                mock.url(),
                &json!({}),
                Arc::clone(&hub),
                CancellationToken::new(),
            ))
            .await
            .expect_err("nothing to bind before publication");

        assert!(
            err.to_string().contains("no admitted GTS manifest"),
            "{err:#}"
        );
        assert!(
            hub.try_get_scoped::<dyn UsageCollectorPluginV1>(&adapter_scope())
                .is_none(),
            "an unadmitted plugin must not expose its adapter"
        );
    }

    /// A shutdown while a startup statement hangs aborts `init` promptly
    /// rather than waiting out the statement's client deadline.
    #[tokio::test]
    async fn init_aborts_when_cancelled_during_startup_io() {
        install_test_crypto_provider();
        // Accepts connections and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local socket");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let mut accepted = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                accepted.push(stream);
            }
        });
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });

        let err = tokio::time::timeout(
            Duration::from_secs(10),
            ClickHouseUsageCollectorPlugin.init(&ctx(
                &format!("http://{addr}"),
                &json!({}),
                hub(),
                cancel,
            )),
        )
        .await
        .expect("cancellation ends init well before the client deadline")
        .expect_err("a cancelled init does not succeed");

        assert!(
            err.to_string().contains("init cancelled during shutdown"),
            "{err:#}"
        );
    }
}

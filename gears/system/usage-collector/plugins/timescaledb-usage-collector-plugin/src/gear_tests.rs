use std::sync::Arc;

use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};
use usage_collector_sdk::UsageCollectorPluginSpecV1;

use super::{INSTANCE_SUFFIX, TimescaleDbUsageCollectorPlugin};

/// Minimal [`ConfigProvider`] serving one fixed gear-config JSON.
///
/// `gear_config_or_default` reads the gear node's `config` sub-object, so the
/// value must be shaped `{ "config": { ... } }`.
struct StaticConfig(serde_json::Value);

impl ConfigProvider for StaticConfig {
    fn get_gear_config(&self, _gear_name: &str) -> Option<&serde_json::Value> {
        Some(&self.0)
    }
}

/// A configuration that validates; its DSN is never dialed by these tests.
fn config() -> StaticConfig {
    StaticConfig(json!({
        "config": {
            "database_url": "postgres://127.0.0.1:1/unused?sslmode=disable",
            "vendor": "acme",
            "priority": 7
        }
    }))
}

/// The runtime publishes exactly the configured instance, before `init`.
#[test]
fn the_manifest_is_the_configured_instance() {
    let manifest = TimescaleDbUsageCollectorPlugin
        .descriptor()
        .build_gts_manifest(&config())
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
/// registry: an empty DSN, a nonempty one that does not parse, and one whose
/// parse error would repeat part of it. A well-formed DSN of an unavailable
/// database is published (see `the_manifest_is_the_configured_instance`).
#[test]
fn an_invalid_config_fails_the_manifest() {
    for dsn in [
        "",
        "not a dsn",
        // sqlx repeats an unknown `sslmode` value, up to the next `&`, in its error.
        "postgres://uc@db/uc?sslmode=require?password=s3cret",
    ] {
        let config = StaticConfig(json!({ "config": { "database_url": dsn } }));
        let err = TimescaleDbUsageCollectorPlugin
            .descriptor()
            .build_gts_manifest(&config)
            .expect_err("an invalid configuration must not be published");
        let err = format!("{err:#}");
        assert!(
            !err.contains("not a dsn") && !err.contains("s3cret"),
            "the error must not echo the DSN: {err}"
        );
    }
}

#[tokio::test]
async fn init_fails_without_an_admitted_manifest_before_startup_io() {
    // The DSN points at a closed port: reaching `build_pool` would surface a
    // connection error instead of the missing manifest.
    let ctx = GearCtx::new(
        "timescaledb-usage-collector-plugin",
        Uuid::from_u128(1),
        Arc::new(config()),
        Arc::new(ClientHub::default()),
        CancellationToken::new(),
    );
    let err = TimescaleDbUsageCollectorPlugin
        .init(&ctx)
        .await
        .expect_err("nothing to bind before publication");
    assert!(
        err.to_string().contains("no admitted GTS manifest"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn init_aborts_before_startup_io_when_already_cancelled() {
    // `cfg.validate()` runs before the cancel race and requires a non-empty
    // `database_url`; the bogus DSN is never dialed because the cancelled token
    // short-circuits before `build_pool`.
    let provider = Arc::new(config());
    let manifest = TimescaleDbUsageCollectorPlugin
        .descriptor()
        .build_gts_manifest(provider.as_ref())
        .expect("manifest");

    let cancel = CancellationToken::new();
    cancel.cancel();

    let ctx = GearCtx::new(
        "timescaledb-usage-collector-plugin",
        Uuid::from_u128(1),
        provider,
        Arc::new(ClientHub::default()),
        cancel,
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest));

    let err = TimescaleDbUsageCollectorPlugin
        .init(&ctx)
        .await
        .expect_err("a cancelled token must abort init before any startup I/O");

    assert!(
        err.to_string().contains("init cancelled during shutdown"),
        "unexpected error: {err}"
    );
}

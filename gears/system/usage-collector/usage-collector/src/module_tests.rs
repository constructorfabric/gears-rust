//! Lifecycle tests for the `UsageCollectorModule` gear.
//!
//! Covers the three failure branches that previously had no direct
//! coverage:
//!
//! 1. `init` returns an error when no `AuthZResolverApi` is registered
//!    in `ClientHub` — and the `ClientHubError` is preserved as the
//!    `anyhow::Error` source (regression for RUST-ERR-001).
//! 2. A second `init` call surfaces the `OnceLock` "already initialized"
//!    guard.
//! 3. `register_rest` invoked before `init` surfaces the
//!    "Service not initialized" guard.

use std::sync::Arc;

use authz_resolver_sdk::AuthZResolverApi;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistryImpl;
use toolkit::config::ConfigProvider;
use toolkit::{ClientHub, Gear, GearCtx, RestApiCapability};
use uuid::Uuid;

use super::UsageCollectorModule;
use crate::domain::test_support::CountingAllowAllResolver;

struct StaticConfigProvider {
    root: serde_json::Value,
}

impl ConfigProvider for StaticConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.root.get(gear)
    }
}

fn make_ctx(hub: Arc<ClientHub>) -> GearCtx {
    let cfg = json!({
        "usage-collector": { "vendor": "test-vendor" }
    });
    GearCtx::new(
        UsageCollectorModule::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(StaticConfigProvider { root: cfg }),
        hub,
        CancellationToken::new(),
    )
}

#[tokio::test]
async fn init_fails_when_authz_resolver_missing() {
    let hub = Arc::new(ClientHub::new());
    let ctx = make_ctx(hub);
    let module = UsageCollectorModule::default();

    let err = module
        .init(&ctx)
        .await
        .expect_err("init must fail when no authz-resolver client is registered");

    let top = format!("{err}");
    assert!(
        top.contains("usage-collector") && top.contains("authz-resolver"),
        "top-level message should name the gear and dependency, got: {top}"
    );

    // RUST-ERR-001 regression: the underlying `ClientHubError` MUST be
    // preserved as `source()` so the `{:#}` chain renders both the
    // contextual message and the not-found cause.
    let source = err
        .source()
        .expect("anyhow::Context::with_context must preserve the ClientHubError source");
    let chain = format!("{err:#}");
    assert!(
        chain.contains("usage-collector") && chain.contains("not found"),
        "alternate-formatted chain should include both context and ClientHubError cause, got: {chain}"
    );
    // Source itself is a `ClientHubError::NotFound`; touch it to keep the
    // assertion hard against API-shape changes.
    let _ = source.to_string();
}

#[tokio::test]
async fn init_fails_when_already_initialized() {
    let hub = Arc::new(ClientHub::new());
    let resolver: Arc<dyn AuthZResolverApi> = CountingAllowAllResolver::new();
    hub.register::<dyn AuthZResolverApi>(resolver);

    let ctx = make_ctx(hub);
    let module = UsageCollectorModule::default();

    module.init(&ctx).await.expect("first init must succeed");

    let err = module
        .init(&ctx)
        .await
        .expect_err("second init must fail with the OnceLock guard");

    let msg = format!("{err}");
    assert!(
        msg.contains("usage-collector") && msg.contains("already initialized"),
        "second-init error should name the gear and the guard, got: {msg}"
    );
}

#[test]
fn register_rest_fails_when_service_not_initialized() {
    let hub = Arc::new(ClientHub::new());
    let ctx = make_ctx(hub);
    let module = UsageCollectorModule::default();
    let openapi = OpenApiRegistryImpl::new();

    let err = module
        .register_rest(&ctx, axum::Router::new(), &openapi)
        .expect_err("register_rest must fail when init has not run");

    let msg = format!("{err}");
    assert!(
        msg.contains("usage-collector") && msg.contains("not initialized"),
        "register_rest error should report the missing Service, got: {msg}"
    );
}

#[tokio::test]
async fn serve_returns_when_cancelled() {
    let hub = Arc::new(ClientHub::new());
    let resolver: Arc<dyn AuthZResolverApi> = CountingAllowAllResolver::new();
    hub.register::<dyn AuthZResolverApi>(resolver);

    let ctx = make_ctx(hub);
    let module = UsageCollectorModule::default();
    module.init(&ctx).await.expect("init must succeed");

    // A pre-cancelled token: the biased select observes cancellation before the
    // first tick, so serve returns Ok promptly with no wall-clock wait.
    let cancel = CancellationToken::new();
    cancel.cancel();
    module
        .serve(cancel)
        .await
        .expect("serve must return Ok when cancelled");
}

#[tokio::test]
async fn serve_fails_before_init() {
    let module = UsageCollectorModule::default();
    let err = module
        .serve(CancellationToken::new())
        .await
        .expect_err("serve must fail when init has not run");
    assert!(
        format!("{err}").contains("serve invoked before init"),
        "unexpected error: {err}"
    );
}

/// The GTS publication `gts_publication(...)` declares: the SDK's declarations
/// (both storage-plugin specs) and this crate's permission catalogue, under
/// this gear's name and version, independent of configuration.
#[test]
fn the_manifest_is_the_sdk_declarations_and_the_permission_catalogue() {
    use toolkit::gts_publication::GtsPublicationCapability as _;

    let manifest = UsageCollectorModule::default()
        .descriptor()
        .build_gts_manifest(&StaticConfigProvider { root: json!({}) })
        .expect("manifest");

    assert_eq!(manifest.publisher_name(), "usage-collector");
    assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));
    let published: std::collections::BTreeSet<String> = manifest
        .documents()
        .iter()
        .map(|(id, _)| id.id().to_owned())
        .collect();
    let declared: std::collections::BTreeSet<String> = usage_collector_sdk::gts_declarations()
        .into_iter()
        .chain(crate::gts_declarations())
        .map(|(id, _)| id)
        .collect();
    assert_eq!(published, declared);

    for spec in [
        usage_collector_sdk::UsageCollectorPluginSpecV1::gts_type_id().as_ref(),
        usage_collector_sdk::v2::UsageCollectorPluginSpecV2::gts_type_id().as_ref(),
    ] {
        assert!(published.contains(spec), "{spec} missing: {published:?}");
    }
    let permissions = published
        .iter()
        .filter(|id| id.starts_with("gts.cf.toolkit.authz.permission.v1~cf.core.uc."))
        .count();
    assert_eq!(permissions, 8, "{published:?}");
}

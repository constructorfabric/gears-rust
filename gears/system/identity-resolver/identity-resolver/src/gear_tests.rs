//! Publication, wiring and the order of the start-up.

use std::time::Duration;

use identity_resolver_sdk::testing::MockIdentityResolver;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit::config::ConfigProvider;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use tracing_test::traced_test;
use types_registry_sdk::testing_platform::{Call, Fault};
use uuid::Uuid;

use super::*;
use crate::domain::test_support::{
    USER, bind, hub_with, named_user, one_line_with, platform, publish, records, users, viewer,
};

struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

fn gear_ctx(section: &Value, hub: &Arc<ClientHub>, cancel: CancellationToken) -> GearCtx {
    GearCtx::new(
        IdentityResolver::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(Config(json!({ "identity-resolver": section }))),
        Arc::clone(hub),
        cancel,
    )
}

#[test]
fn the_gear_publishes_the_declarations_of_the_sdk() {
    let manifest = IdentityResolver::default()
        .descriptor()
        .build_gts_manifest(&Config(json!({})))
        .expect("manifest");

    assert_eq!(manifest.publisher_name(), "identity-resolver");
    assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));
    let ids: Vec<_> = manifest.documents().iter().map(|(id, _)| id.id()).collect();
    let declared = identity_resolver_sdk::gts_declarations();
    let declared: Vec<_> = declared.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, declared);
    let plugin_type = identity_resolver_sdk::IdentityResolverPluginSpecV1::gts_type_id();
    assert_eq!(
        plugin_type.as_ref(),
        "gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~"
    );
    assert!(ids.contains(&plugin_type.as_ref()), "{ids:?}");
}

#[tokio::test]
async fn init_puts_the_contract_into_the_hub() {
    let (hub, _registry) = hub_with(records());
    let section = json!({ "config": { "vendor": "acme" } });
    let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());

    let gear = IdentityResolver::default();
    gear.init(&gear_ctx).await.expect("init");
    let api = hub.get::<dyn IdentityResolverApi>().expect("the contract");
    let early = api.get_users(viewer(), users(&[USER])).await;
    assert!(
        matches!(early, Err(CanonicalError::ServiceUnavailable { .. })),
        "{early:?}"
    );
    gear.post_init(&gear_ctx).await.expect("post_init");

    let found = api.get_users(viewer(), users(&[USER])).await.unwrap();
    assert_eq!(found.users, [named_user()]);
}

/// The resolver keeps the plugin that it selects. A gear that asks in its own
/// `init` would fix one of the plugins that are there by then.
#[tokio::test]
async fn a_call_before_post_init_is_unavailable_and_selects_nothing() {
    let (hub, registry) = platform();
    let best = publish(&registry, "cf.test.best.plugin.v1", "acme", 1);
    let other = publish(&registry, "cf.test.other.plugin.v1", "acme", 2);
    bind(&hub, &other, Arc::new(MockIdentityResolver::default()));
    let section = json!({ "config": { "vendor": "acme" } });
    let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());
    let gear = IdentityResolver::default();
    gear.init(&gear_ctx).await.expect("init");
    let api = hub.get::<dyn IdentityResolverApi>().expect("the contract");

    // Another gear asks in its `init`, before the last plugin has had its own.
    let early = api.get_users(viewer(), users(&[USER])).await;
    assert!(
        matches!(early, Err(CanonicalError::ServiceUnavailable { .. })),
        "{early:?}"
    );
    assert_eq!(registry.calls(Call::List), 0);
    bind(&hub, &best, records());
    gear.post_init(&gear_ctx).await.expect("post_init");

    let found = api.get_users(viewer(), users(&[USER])).await.unwrap();
    assert_eq!(
        found.users,
        [named_user()],
        "the plugin with the lowest value"
    );
}

/// The `init` of the gear with the settings `rest` and the wiring `entry` of its
/// contract.
async fn init_with_wiring(entry: Value, rest: Value) -> anyhow::Result<Arc<ClientHub>> {
    let (hub, _registry) = hub_with(records());
    let section = json!({
        "config": { "vendor": "acme", "rest": rest },
        "clients": { "provides": { "identity_resolver_api": entry } },
    });
    let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());
    let gear = IdentityResolver::default();
    let init = gear.init(&gear_ctx).await;
    let api = hub.try_get::<dyn IdentityResolverApi>();
    assert_eq!(api.is_some(), init.is_ok());
    init?;
    gear.post_init(&gear_ctx).await?;
    Ok(hub)
}

/// A wiring to an address where nobody listens.
fn remote() -> Value {
    json!({
        "transport": "rest", "endpoint": "http://127.0.0.1:1", "require_tls": false,
        "timeout": "2s",
    })
}

/// Without the routes nobody can call back, so there is no loop.
#[tokio::test]
async fn a_remote_wiring_gives_the_remote_client() {
    let hub = init_with_wiring(remote(), json!({})).await.expect("remote");
    let api = hub.get::<dyn IdentityResolverApi>().expect("the contract");
    let of_the_viewer = SecurityContext::builder()
        .subject_id(viewer().subject_id())
        .subject_tenant_id(viewer().subject_tenant_id())
        .bearer_token("a-bearer".to_owned())
        .build()
        .unwrap();
    // The local plugin would answer.
    let answer = api.get_users(of_the_viewer, users(&[USER])).await;
    assert!(
        matches!(answer, Err(CanonicalError::ServiceUnavailable { .. })),
        "{answer:?}"
    );

    let local = init_with_wiring(json!({ "transport": "local" }), json!({})).await;
    let api = local.expect("local").get::<dyn IdentityResolverApi>();
    let found = api.unwrap().get_users(viewer(), users(&[USER])).await;
    assert_eq!(found.unwrap().users, [named_user()]);
}

/// The bearer of the viewer is in each call.
#[tokio::test]
async fn a_remote_wiring_wants_https() {
    let mut plain = remote();
    plain.as_object_mut().unwrap().remove("require_tls");
    let err = init_with_wiring(plain, json!({})).await;
    let err = format!("{:#}", err.err().expect("plain text"));
    assert!(err.contains("IdentityResolverApi"), "{err}");
    assert!(err.contains("https"), "the scheme is the reason: {err}");
}

#[tokio::test]
async fn a_remote_wiring_and_the_routes_exclude_each_other() {
    let err = init_with_wiring(remote(), json!({ "enabled": true })).await;
    let err = err.err().expect("both").to_string();
    let path = "gears.identity-resolver.clients.provides.identity_resolver_api";
    assert!(err.contains(path), "{err}");
    assert!(err.contains("rest.enabled"), "{err}");
}

#[tokio::test]
async fn an_invalid_config_is_refused() {
    let hub = Arc::new(ClientHub::new());
    let section = json!({ "config": { "rest": { "max_body_bytes": 0 } } });
    let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());

    let err = IdentityResolver::default().init(&gear_ctx).await;

    let err = err.expect_err("no body fits").to_string();
    assert!(err.contains("rest.max_body_bytes"), "{err}");
}

#[tokio::test]
async fn a_phase_before_init_is_an_error() {
    let hub = Arc::new(ClientHub::new());
    let gear_ctx = gear_ctx(&json!({}), &hub, CancellationToken::new());
    let gear = IdentityResolver::default();

    gear.post_init(&gear_ctx).await.expect_err("post_init");
    let openapi = toolkit::api::OpenApiRegistryImpl::new();
    gear.register_rest(&gear_ctx, axum::Router::new(), &openapi)
        .expect_err("register_rest");
    assert!(!gear.advertised_in_directory());
}

// The start-up with `rest.enabled`.

/// The gear for `vendor` with `rest.enabled`, after its start-up.
async fn started(hub: &Arc<ClientHub>, vendor: &str) -> IdentityResolver {
    let section = json!({ "config": { "vendor": vendor, "rest": { "enabled": true } } });
    let gear_ctx = gear_ctx(&section, hub, CancellationToken::new());
    let gear = IdentityResolver::default();
    gear.init(&gear_ctx).await.expect("init");
    gear.post_init(&gear_ctx).await.expect("post_init");
    gear
}

/// The host runs `post_init` of one gear after the other, and it mounts no route of the
/// process before the last one ends. So the resolver asks nobody there.
#[tokio::test(start_paused = true)]
async fn the_start_up_does_not_wait_for_a_registry_that_is_down_or_silent() {
    let down = CanonicalError::service_unavailable().create();
    for fault in [
        Fault::on(Call::List).fail(down),
        Fault::on(Call::List).delay(Duration::from_secs(3600)),
    ] {
        let (hub, registry) = hub_with(records());
        registry.inject(fault);
        let before = tokio::time::Instant::now();

        let gear = started(&hub, "acme").await;

        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(registry.calls(Call::List), 0);
        assert!(gear.advertised_in_directory());
    }
}

/// A wrong vendor does not stop the process. It shows with the first call: an error for
/// the caller, and a warning with the reason and the vendor for the operator.
#[traced_test]
#[tokio::test]
async fn without_a_plugin_of_its_vendor_the_gear_starts_and_each_call_is_unavailable() {
    let (hub, _registry) = hub_with(records());

    let gear = started(&hub, "globex").await;

    assert!(gear.advertised_in_directory());
    assert!(!logs_contain("plugin_not_found"), "nobody has asked yet");
    let api = hub.get::<dyn IdentityResolverApi>().expect("the contract");
    for _ in 0..3 {
        let answer = api.get_users(viewer(), users(&[USER])).await;
        assert!(
            matches!(answer, Err(CanonicalError::ServiceUnavailable { .. })),
            "{answer:?}"
        );
    }
    let warning = "vendor=globex outcome=\"no_plugin\" reason=\"plugin_not_found\"";
    logs_assert(one_line_with(warning));
}

/// Without the routes it is the same.
#[tokio::test]
async fn an_embedded_resolver_starts_without_a_plugin_and_asks_nobody() {
    let (hub, registry) = hub_with(records());
    let section = json!({ "config": { "vendor": "globex" } });
    let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());
    let gear = IdentityResolver::default();

    gear.init(&gear_ctx).await.expect("init");
    gear.post_init(&gear_ctx).await.expect("post_init");

    assert_eq!(registry.calls(Call::List), 0);
    assert!(!gear.advertised_in_directory());
}

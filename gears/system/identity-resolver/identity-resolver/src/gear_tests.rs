//! Publication, wiring and the order of the start-up.

use identity_resolver_sdk::UserGroupState;
use identity_resolver_sdk::testing::MockIdentityResolver;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit::config::ConfigProvider;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use tracing_test::traced_test;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::*;
use crate::domain::test_support::{
    GROUP, USER, add_directory, bind, ctx, direct, group_state, hub_with, named_user, one_group,
    one_line_with, platform, publish, records, users, viewer,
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
    let plugin_type = identity_resolver_sdk::IdentityDirectoryPluginSpecV1::gts_type_id();
    assert_eq!(
        plugin_type.as_ref(),
        "gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_directory.plugin.v1~"
    );
    assert!(ids.contains(&plugin_type.as_ref()), "{ids:?}");
}

#[tokio::test]
async fn init_puts_both_contracts_into_the_hub() {
    let platform = hub_with(one_group());
    add_directory(&platform, "cf.test.records.plugin.v1", "globex", records());
    let (hub, _registry) = platform;
    let section = json!({ "config": { "vendor": "acme", "directory": { "vendor": "globex" } } });
    let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());

    let gear = IdentityResolver::default();
    gear.init(&gear_ctx).await.expect("init");
    let api = hub.get::<dyn IdentityResolverApi>().expect("the contract");
    let directory = hub.get::<dyn IdentityDirectoryApi>().expect("the records");
    let early = directory.get_users(viewer(), users(&[USER])).await;
    assert!(
        matches!(early, Err(CanonicalError::ServiceUnavailable { .. })),
        "{early:?}"
    );
    gear.post_init(&gear_ctx).await.expect("post_init");

    let groups = api.get_direct_group_ids(ctx(), direct()).await.unwrap();
    assert_eq!(groups.group_ids, [GROUP]);
    let found = directory.get_users(viewer(), users(&[USER])).await.unwrap();
    assert_eq!(found.users, [named_user()]);
    let state = api.get_group_state(ctx(), group_state()).await;
    assert_eq!(state.unwrap().state, UserGroupState::Active);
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
    let early = api.get_direct_group_ids(ctx(), direct()).await;
    assert!(
        matches!(early, Err(CanonicalError::ServiceUnavailable { .. })),
        "{early:?}"
    );
    assert_eq!(registry.calls(Call::List), 0);
    bind(&hub, &best, one_group());
    gear.post_init(&gear_ctx).await.expect("post_init");

    let groups = api.get_direct_group_ids(ctx(), direct()).await.unwrap();
    assert_eq!(
        groups.group_ids,
        [GROUP],
        "the plugin with the lowest value"
    );
}

/// The `init` of the gear with the settings `rest` and the wiring `entry` of its
/// contract `key`.
async fn init_with_wiring(key: &str, entry: Value, rest: Value) -> anyhow::Result<Arc<ClientHub>> {
    let platform = hub_with(one_group());
    add_directory(&platform, "cf.test.records.plugin.v1", "acme", records());
    let (hub, _registry) = platform;
    let section = json!({
        "config": { "vendor": "acme", "rest": rest },
        "clients": { "provides": { key: entry } },
    });
    let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());
    let gear = IdentityResolver::default();
    let init = gear.init(&gear_ctx).await;
    let records = hub.try_get::<dyn IdentityDirectoryApi>();
    assert_eq!(records.is_some(), init.is_ok());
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

#[tokio::test]
async fn a_remote_wiring_of_the_complete_facts_is_refused_by_its_path() {
    let key = "identity_resolver_api";
    init_with_wiring(key, json!({ "transport": "local" }), json!({}))
        .await
        .expect("local");

    for rest in [json!({}), json!({ "enabled": true })] {
        let err = init_with_wiring(key, remote(), rest).await.err();
        let err = err.expect("remote").to_string();
        let path = "gears.identity-resolver.clients.provides.identity_resolver_api";
        assert!(err.contains(path), "{err}");
    }
}

/// Without the routes of the directory nobody can call back, so there is no loop.
#[tokio::test]
async fn a_remote_wiring_of_the_directory_gives_the_remote_client() {
    let key = "identity_directory_api";
    for rest in [json!({}), json!({ "enabled": true })] {
        let hub = init_with_wiring(key, remote(), rest).await.expect("remote");

        let records = hub.get::<dyn IdentityDirectoryApi>().expect("the records");
        let of_the_viewer = SecurityContext::builder()
            .subject_id(viewer().subject_id())
            .subject_tenant_id(viewer().subject_tenant_id())
            .bearer_token("a-bearer".to_owned())
            .build()
            .unwrap();
        // The local plugin would answer.
        let answer = records.get_users(of_the_viewer, users(&[USER])).await;
        assert!(
            matches!(answer, Err(CanonicalError::ServiceUnavailable { .. })),
            "{answer:?}"
        );
        let groups = hub.get::<dyn IdentityResolverApi>().expect("the groups");
        let groups = groups.get_direct_group_ids(ctx(), direct()).await;
        assert_eq!(groups.unwrap().group_ids, [GROUP], "from the local plugin");
    }

    let local = init_with_wiring(key, json!({ "transport": "local" }), json!({})).await;
    let records = local.expect("local").get::<dyn IdentityDirectoryApi>();
    let found = records.unwrap().get_users(viewer(), users(&[USER])).await;
    assert_eq!(found.unwrap().users, [named_user()]);
}

/// The bearer of the viewer is in each call.
#[tokio::test]
async fn a_remote_wiring_of_the_directory_wants_https() {
    let mut plain = remote();
    plain.as_object_mut().unwrap().remove("require_tls");
    let err = init_with_wiring("identity_directory_api", plain, json!({})).await;
    let err = err.err().expect("plain text").to_string();
    assert!(err.contains("IdentityDirectoryApi"), "{err}");
}

#[traced_test]
#[tokio::test]
async fn an_ignored_vendor_of_the_directory_is_logged_once_at_start_up() {
    let start = |wiring: Value, directory: Value| async move {
        let section = json!({
            "config": { "vendor": "acme", "directory": directory },
            "clients": { "provides": { "identity_directory_api": wiring } },
        });
        let hub = hub_with(one_group()).0;
        let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());
        let gear = IdentityResolver::default();
        gear.init(&gear_ctx).await.expect("init");
    };
    let line = "`directory.vendor` is ignored";

    start(remote(), json!({})).await;
    start(
        json!({ "transport": "local" }),
        json!({ "vendor": "globex" }),
    )
    .await;
    assert!(!logs_contain(line));
    start(remote(), json!({ "vendor": "globex" })).await;
    logs_assert(one_line_with(line));
}

#[tokio::test]
async fn a_remote_wiring_of_the_directory_and_its_routes_exclude_each_other() {
    let rest = json!({ "enabled": true, "directory_enabled": true });
    let err = init_with_wiring("identity_directory_api", remote(), rest).await;
    let err = err.err().expect("both").to_string();
    let path = "gears.identity-resolver.clients.provides.identity_directory_api";
    assert!(err.contains(path), "{err}");
    assert!(err.contains("rest.directory_enabled"), "{err}");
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

// The start-up of the REST role.

/// `init` and `post_init` of a gear with `rest.enabled`.
async fn start(
    hub: &Arc<ClientHub>,
    vendor: &str,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let section = json!({ "config": { "vendor": vendor, "rest": { "enabled": true } } });
    let gear_ctx = gear_ctx(&section, hub, cancel);
    let gear = IdentityResolver::default();
    gear.init(&gear_ctx).await.expect("init");
    gear.post_init(&gear_ctx).await
}

fn outage() -> CanonicalError {
    CanonicalError::service_unavailable().create()
}

fn hub() -> (Arc<ClientHub>, Arc<MockTypesRegistry>) {
    hub_with(Arc::new(MockIdentityResolver::default()))
}

#[tokio::test]
async fn the_rest_role_starts_with_a_selected_plugin() {
    let (hub, registry) = hub();
    start(&hub, "acme", CancellationToken::new())
        .await
        .expect("selected");
    assert_eq!(registry.calls(Call::List), 1);
}

#[tokio::test]
async fn the_rest_role_does_not_start_without_a_plugin_of_its_vendor() {
    let (hub, _registry) = hub();
    let err = start(&hub, "globex", CancellationToken::new())
        .await
        .expect_err("no plugin")
        .to_string();
    assert!(err.contains("plugin_not_found"), "{err}");
    assert!(err.contains("'globex'"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn the_rest_role_waits_for_a_registry_that_is_down() {
    let (hub, registry) = hub();
    registry.inject(Fault::on(Call::List).first(6).fail(outage()));
    let started = tokio::time::Instant::now();

    start(&hub, "acme", CancellationToken::new())
        .await
        .expect("selected after the outage");

    assert_eq!(registry.calls(Call::List), 7);
    // 1, 2, 4 and 8 seconds, then 10 seconds each.
    assert_eq!(started.elapsed().as_secs(), 35);
}

/// Any other failure of the registry does not pass, so there is no wait for it.
#[tokio::test(start_paused = true)]
async fn the_rest_role_does_not_wait_for_a_registry_that_refuses() {
    let (hub, registry) = hub();
    registry.inject(Fault::on(Call::List).fail(CanonicalError::internal("no").create()));

    let err = start(&hub, "acme", CancellationToken::new())
        .await
        .expect_err("refused")
        .to_string();

    assert!(err.contains("registry_failed"), "{err}");
    assert_eq!(registry.calls(Call::List), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_wait_with_an_error() {
    let (hub, registry) = hub();
    registry.inject(Fault::on(Call::List).fail(outage()));
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        stop.cancel();
    });

    let err = start(&hub, "acme", cancel)
        .await
        .expect_err("stopped")
        .to_string();

    assert!(
        err.contains("stopped before a plugin was selected"),
        "{err}"
    );
}

#[tokio::test]
async fn a_stop_wins_over_a_plugin_that_is_ready() {
    let (hub, _registry) = hub();
    let cancel = CancellationToken::new();
    cancel.cancel();
    start(&hub, "acme", cancel).await.expect_err("stopped");
}

/// Each contract is served with its own plugin, and neither needs the plugin of the
/// other.
#[tokio::test]
async fn a_served_contract_needs_its_own_plugin_and_no_other() {
    let facts = json!({ "enabled": true });
    let names = json!({ "directory_enabled": true });
    let both = json!({ "enabled": true, "directory_enabled": true });
    let (no_facts, no_names) = ("identity resolver cannot", "identity directory cannot");
    for (rest, with_facts, with_names, expected) in [
        (&facts, true, false, Ok(1)),
        (&facts, false, true, Err((no_facts, "config.vendor"))),
        (&names, false, true, Ok(1)),
        (
            &names,
            true,
            false,
            Err((no_names, "config.directory.vendor")),
        ),
        (&both, true, true, Ok(2)),
        (
            &both,
            true,
            false,
            Err((no_names, "config.directory.vendor")),
        ),
        (&both, false, true, Err((no_facts, "config.vendor"))),
    ] {
        let case = format!("{rest}, facts: {with_facts}, names: {with_names}");
        let platform = if with_facts { hub() } else { platform() };
        if with_names {
            add_directory(&platform, "cf.test.records.plugin.v1", "acme", records());
        }
        let (hub, registry) = platform;
        let section = json!({ "config": { "vendor": "acme", "rest": rest } });
        let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());
        let gear = IdentityResolver::default();
        gear.init(&gear_ctx).await.expect("init");

        let started = gear.post_init(&gear_ctx).await;

        match (started, expected) {
            // Nobody asks for a plugin of a contract that is not served.
            (Ok(()), Ok(selections)) => {
                assert_eq!(registry.calls(Call::List), selections, "{case}");
                assert!(gear.advertised_in_directory(), "{case}");
            }
            (Err(err), Err((contract, setting))) => {
                let err = err.to_string();
                assert!(err.contains(contract), "{case}: {err}");
                assert!(err.contains("plugin_not_found"), "{case}: {err}");
                assert!(err.contains(setting), "{case}: {err}");
            }
            (started, _) => panic!("{case}: {started:?}"),
        }
    }
}

/// An embedded resolver must not stop a process whose gears may never ask it.
#[tokio::test]
async fn an_embedded_resolver_starts_without_a_plugin_and_asks_nobody() {
    let (hub, registry) = hub();
    let section = json!({ "config": { "vendor": "globex" } });
    let gear_ctx = gear_ctx(&section, &hub, CancellationToken::new());
    let gear = IdentityResolver::default();

    gear.init(&gear_ctx).await.expect("init");
    gear.post_init(&gear_ctx).await.expect("post_init");

    assert_eq!(registry.calls(Call::List), 0);
}

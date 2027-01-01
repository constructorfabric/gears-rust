//! The plugin from its configuration to an answer of the resolver.

use identity_resolver::gear::IdentityResolver;
use identity_resolver_sdk::{
    GetUsersRequest, IdentityResolverApi, IsUserInTenantRequest, TenantId, UserId,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::config::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability as _};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use tracing_test::traced_test;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::*;

const TENANT: Uuid = Uuid::from_u128(0x7e4a_0001);
const USER: Uuid = Uuid::from_u128(0x000a_11ce_0001);
const HIDDEN: Uuid = Uuid::from_u128(0x000a_11ce_0002);
/// A part of every name.
const NAME: &str = "name-sentinel-0f3c";

struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

/// The settings of both gears: the plugin with `plugin`, the resolver for `acme`.
fn config(plugin: &Value) -> Config {
    Config(json!({
        "static-identity-plugin": { "config": plugin },
        "identity-resolver": { "config": { "vendor": "acme" } },
    }))
}

fn two_users() -> Value {
    json!({
        "vendor": "acme",
        "priority": 7,
        "users": [
            {
                "tenant_id": TENANT, "id": USER,
                "username": format!("{NAME}-username"), "display_name": format!("{NAME}-shown"),
            },
            { "tenant_id": TENANT, "id": HIDDEN, "email": NAME, "hidden_from": "everyone" },
        ],
        "verifiers": [{ "tenant_id": TENANT, "subject_id": USER }],
    })
}

fn manifest(config: &Config) -> GtsManifest {
    StaticIdentityPlugin
        .descriptor()
        .build_gts_manifest(config)
        .expect("manifest")
}

fn gear_ctx(gear: &str, config: Config, hub: &Arc<ClientHub>) -> GearCtx {
    let id = Uuid::from_u128(1);
    let cancel = CancellationToken::new();
    GearCtx::new(gear, id, Arc::new(config), Arc::clone(hub), cancel)
}

/// `init` of the plugin with `plugin`, after the publication of its instance.
async fn init(plugin: &Value, hub: &Arc<ClientHub>) -> anyhow::Result<()> {
    let published = manifest(&config(plugin));
    let ctx = gear_ctx("static-identity-plugin", config(plugin), hub)
        .with_gts_publication_manifest_for_test(Arc::new(published));
    StaticIdentityPlugin.init(&ctx).await
}

#[test]
fn the_published_instance_has_the_configured_vendor_and_priority() {
    let manifest = manifest(&config(&two_users()));

    let ids: Vec<_> = manifest.documents().iter().map(|(id, _)| id.id()).collect();
    assert_eq!(
        ids,
        [
            "gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~\
          cf.builtin.static_identity_resolver.plugin.v1"
        ]
    );
    let (_, document) = &manifest.documents()[0];
    assert_eq!(document["vendor"], "acme");
    assert_eq!(document["priority"], 7);
}

#[test]
fn a_process_that_only_publishes_needs_no_configuration() {
    let manifest = manifest(&Config(json!({})));
    assert_eq!(manifest.documents().len(), 1);
    let (_, document) = &manifest.documents()[0];
    assert_eq!(document["vendor"], "constructorfabric");
    assert_eq!(document["priority"], 100);
}

/// These two are read before `init`, and the message is the one of `serde`. No name is in
/// them. The README says it.
#[test]
fn a_wrong_priority_is_quoted_and_a_wrong_user_is_not_read_yet() {
    let build = |plugin: Value| {
        let plugin = config(&plugin);
        StaticIdentityPlugin
            .descriptor()
            .build_gts_manifest(&plugin)
    };
    let err = build(json!({ "priority": "first" })).expect_err("no number");
    assert!(format!("{err:#}").contains("first"), "{err:#}");
    build(json!({ "users": NAME })).expect("the instance needs no users");
}

/// Without its users the plugin would say of everybody that they are not there.
#[tokio::test]
async fn a_plugin_without_a_valid_configuration_does_not_start_and_binds_nothing() {
    let user = |key: &str, value: Value| {
        let mut user = json!({ "tenant_id": TENANT, "id": USER });
        user[key] = value;
        json!({ "users": [user] })
    };
    let verifiers = |verifiers: Value| json!({ "users": [], "verifiers": verifiers });
    for (plugin, message) in [
        (json!({}), "missing field `users`"),
        (json!({ "verifiers": [] }), "missing field `users`"),
        (
            json!({ "users": [{ "id": USER }] }),
            "users[0]: missing field `tenant_id`",
        ),
        (
            verifiers(json!([{ "tenant_id": TENANT }])),
            "verifiers[0]: missing field `subject_id`",
        ),
        (
            user("hidden_from", json!([Uuid::nil()])),
            "users[0].hidden_from[0]",
        ),
        (json!({ "users": [], "usrs": NAME }), "usrs"),
        (json!({ "users": [], "extra": [{ "name": NAME }] }), "extra"),
        // `serde` quotes each of these values.
        (user("surname", json!(NAME)), "users[0].surname"),
        (user("id", json!(NAME)), "users[0].id"),
        (user("email", json!([NAME])), "users[0].email"),
        (user("hidden_from", json!(NAME)), "users[0].hidden_from"),
        (
            user("hidden_from", json!([USER, NAME])),
            "users[0].hidden_from[1]",
        ),
        (json!({ "users": NAME }), "users"),
        (
            verifiers(json!([{ "tenant_id": TENANT, "subject_id": NAME }])),
            "verifiers[0].subject_id",
        ),
    ] {
        let hub = Arc::new(ClientHub::new());

        let err = init(&plugin, &hub).await.expect_err(message);

        assert!(format!("{err:#}").contains(message), "{err:#}");
        assert!(!format!("{err:#}").contains(NAME), "{err:#}");
        let published = manifest(&config(&plugin));
        assert_eq!(published.documents().len(), 1);
        for (id, _) in published.documents() {
            let scope = ClientScope::gts_id(id.id());
            let bound = hub.try_get_scoped::<dyn IdentityResolverPluginBackend>(&scope);
            assert!(bound.is_none(), "{message}");
        }
    }
}

/// Both gears on one Hub, as a process with an embedded resolver has them.
async fn process(plugin: &Value) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);
    for (id, content) in manifest(&config(plugin)).documents() {
        registry.seed(id.id(), content.clone());
    }
    init(plugin, &hub).await.expect("plugin");
    let resolver = gear_ctx("identity-resolver", config(plugin), &hub);
    let gear = IdentityResolver::default();
    gear.init(&resolver).await.expect("resolver");
    gear.post_init(&resolver).await.expect("post_init");
    hub
}

fn viewer(subject: Uuid) -> SecurityContext {
    let ctx = SecurityContext::builder().subject_id(subject);
    ctx.subject_tenant_id(TENANT).build().unwrap()
}

#[traced_test]
#[tokio::test]
async fn the_resolver_answers_from_the_configuration_and_no_log_line_has_a_name() {
    let hub = process(&two_users()).await;
    let records = hub.get::<dyn IdentityResolverApi>().expect("the records");
    let tenant = TenantId(TENANT);
    let everybody = [USER, HIDDEN].map(UserId);

    let request = GetUsersRequest::new(tenant, everybody);
    let found = records
        .get_users(viewer(USER), request)
        .await
        .expect("users");
    assert_eq!(found.users.len(), 1);
    let shown = found.users[0].display_name.clone();
    assert_eq!(shown, Some(format!("{NAME}-shown")));
    assert_eq!(found.users[0].email, None);
    let verify = |id| IsUserInTenantRequest::new(tenant, UserId(id));
    let answer = records
        .is_user_in_tenant(viewer(USER), verify(HIDDEN))
        .await;
    assert!(answer.expect("a verification").in_tenant);

    assert!(logs_contain("static identity plugin"));
    assert!(!logs_contain(NAME));
    assert!(!logs_contain(&USER.to_string()));
    assert!(!logs_contain(&HIDDEN.to_string()));
}

/// Without the setting nobody has the permission to verify.
#[tokio::test]
async fn by_default_nobody_may_verify() {
    let mut plugin = two_users();
    plugin.as_object_mut().unwrap().remove("verifiers");
    let hub = process(&plugin).await;
    let records = hub.get::<dyn IdentityResolverApi>().expect("the records");

    let request = IsUserInTenantRequest::new(TenantId(TENANT), UserId(USER));
    let answer = records.is_user_in_tenant(viewer(USER), request).await;

    assert!(
        matches!(answer, Err(CanonicalError::PermissionDenied { .. })),
        "{answer:?}"
    );
}

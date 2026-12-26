//! The plugin from its configuration to an answer of the resolver.

use identity_resolver::gear::IdentityResolver;
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetGroupStateRequest, GetGroupStateResponse, GetGroupsRequest,
    GetUsersRequest, IdentityDirectoryApi, IdentityResolverApi, IsUserInTenantRequest, TenantId,
    UserGroupId, UserGroupState, UserId, UserRef,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::config::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability as _};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use tracing_test::traced_test;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::*;

const TENANT: Uuid = Uuid::from_u128(0x7e4a_0001);
const USER: Uuid = Uuid::from_u128(0x000a_11ce_0001);
const HIDDEN: Uuid = Uuid::from_u128(0x000a_11ce_0002);
const GROUP: Uuid = Uuid::from_u128(0x6e0_0001);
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

fn one_group() -> Value {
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
        "groups": [{
            "tenant_id": TENANT, "id": GROUP, "name": format!("{NAME}-group"),
            "members": [USER], "role_assignable": true,
        }],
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
fn both_published_instances_have_the_configured_vendor_and_priority() {
    let manifest = manifest(&config(&one_group()));

    let ids: Vec<_> = manifest.documents().iter().map(|(id, _)| id.id()).collect();
    assert_eq!(
        ids,
        [
            "gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_directory.plugin.v1~\
             cf.builtin.static_identity_directory.plugin.v1",
            "gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~\
             cf.builtin.static_identity_resolver.plugin.v1",
        ]
    );
    for (_, document) in manifest.documents() {
        assert_eq!(document["vendor"], "acme");
        assert_eq!(document["priority"], 7);
    }
}

#[test]
fn a_process_that_only_publishes_needs_no_configuration() {
    let manifest = manifest(&Config(json!({})));
    assert_eq!(manifest.documents().len(), 2);
    for (_, document) in manifest.documents() {
        assert_eq!(document["vendor"], "constructorfabric");
        assert_eq!(document["priority"], 100);
    }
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

/// Without its users and groups the plugin would say of everybody that they are not
/// there and have no groups.
#[tokio::test]
async fn a_plugin_without_a_valid_configuration_does_not_start_and_binds_nothing() {
    let nil = json!([{
        "tenant_id": TENANT, "id": GROUP, "name": NAME, "members": [Uuid::nil()],
        "role_assignable": true,
    }]);
    let no_name = json!([{
        "tenant_id": TENANT, "id": GROUP, "members": [], "role_assignable": true,
    }]);
    let not_assignable = json!([{
        "tenant_id": TENANT, "id": GROUP, "name": NAME, "members": [],
    }]);
    // A group that is absent is not in the list.
    let absent = json!([{
        "tenant_id": TENANT, "id": GROUP, "name": NAME, "members": [],
        "state": "absent", "role_assignable": false,
    }]);
    let user = |key: &str, value: Value| {
        let mut user = json!({ "tenant_id": TENANT, "id": USER });
        user[key] = value;
        json!({ "users": [user], "groups": [] })
    };
    for (plugin, message) in [
        (json!({ "users": [] }), "missing field `groups`"),
        (json!({ "groups": [] }), "missing field `users`"),
        (
            json!({ "users": [], "groups": nil }),
            "groups[0].members[0]",
        ),
        (
            json!({ "users": [], "groups": no_name }),
            "groups[0]: missing field `name`",
        ),
        (
            json!({ "users": [], "groups": not_assignable }),
            "groups[0]: missing field `role_assignable`",
        ),
        (json!({ "users": [], "groups": absent }), "groups[0].state"),
        (json!({ "users": [], "groups": [], "grops": NAME }), "grops"),
        // `serde` quotes each of these values.
        (user("surname", json!(NAME)), "users[0].surname"),
        (user("id", json!(NAME)), "users[0].id"),
        (user("email", json!([NAME])), "users[0].email"),
        (user("hidden_from", json!(NAME)), "users[0].hidden_from"),
        (
            user("hidden_from", json!([USER, NAME])),
            "users[0].hidden_from[1]",
        ),
        (json!({ "users": NAME, "groups": [] }), "users"),
    ] {
        let hub = Arc::new(ClientHub::new());

        let err = init(&plugin, &hub).await.expect_err(message);

        assert!(format!("{err:#}").contains(message), "{err:#}");
        assert!(!format!("{err:#}").contains(NAME), "{err:#}");
        let published = manifest(&config(&plugin));
        assert_eq!(published.documents().len(), 2);
        for (id, _) in published.documents() {
            let scope = ClientScope::gts_id(id.id());
            let resolver = hub.try_get_scoped::<dyn IdentityResolverPluginBackend>(&scope);
            let directory = hub.try_get_scoped::<dyn IdentityDirectoryPluginBackend>(&scope);
            assert!(resolver.is_none() && directory.is_none(), "{message}");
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

#[tokio::test]
async fn the_resolver_answers_from_the_configuration() {
    let hub = process(&one_group()).await;

    let api = hub.get::<dyn IdentityResolverApi>().expect("the contract");
    let ctx = PlatformSecurityContext::outbound_marker();
    let user = UserRef::new(TenantId(TENANT), UserId(USER));
    let groups = api
        .get_direct_group_ids(ctx.clone(), GetDirectGroupIdsRequest::new(user))
        .await
        .expect("groups");
    assert_eq!(groups.group_ids, [UserGroupId(GROUP)]);
    let group = GetGroupStateRequest::new(TenantId(TENANT), UserGroupId(GROUP));
    let answer = api.get_group_state(ctx, group).await;
    let active = GetGroupStateResponse::new(UserGroupState::Active, true);
    assert_eq!(answer.expect("an answer"), active);
}

fn viewer(subject: Uuid) -> SecurityContext {
    let ctx = SecurityContext::builder().subject_id(subject);
    ctx.subject_tenant_id(TENANT).build().unwrap()
}

#[traced_test]
#[tokio::test]
async fn the_records_come_from_the_configuration_and_get_into_no_log_line() {
    let hub = process(&one_group()).await;
    let records = hub.get::<dyn IdentityDirectoryApi>().expect("the records");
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
    let request = GetGroupsRequest::new(tenant, [UserGroupId(GROUP)]);
    let found = records.get_groups(viewer(USER), request).await;
    assert_eq!(
        found.expect("groups").groups[0].name,
        format!("{NAME}-group")
    );
    let verify = |id| IsUserInTenantRequest::new(UserRef::new(tenant, UserId(id)));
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
    let mut plugin = one_group();
    plugin.as_object_mut().unwrap().remove("verifiers");
    let hub = process(&plugin).await;
    let records = hub.get::<dyn IdentityDirectoryApi>().expect("the records");

    let user = UserRef::new(TenantId(TENANT), UserId(USER));
    let answer = records.is_user_in_tenant(viewer(USER), IsUserInTenantRequest::new(user));
    let answer = answer.await;

    assert!(
        matches!(answer, Err(CanonicalError::PermissionDenied { .. })),
        "{answer:?}"
    );
}

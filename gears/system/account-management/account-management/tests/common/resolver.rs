//! The Identity Resolver with AM behind it, as the gears of a process see it.

use std::sync::Arc;
use std::time::Duration;

use account_management::domain::ports::metrics::NoopMetrics;
use account_management::domain::user_group::reader::UserGroupReader;
use account_management::identity_plugin::FactsPlugin;
use account_management::infra::storage::repo_impl::{AmDbProvider, MembershipReadRepoImpl};
use account_management::infra::user_group::guard::PublishedGrantGuard;
use identity_resolver::gear::IdentityResolver;
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetGroupStateRequest, IdentityDirectoryApi, IdentityResolverApi,
    IdentityResolverPluginBackend, IdentityResolverPluginSpecV1, TenantId, UserGroupId,
    UserGroupState, UserId, UserRef,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::gts::PluginV1;
use toolkit::{ClientHub, Gear, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

/// The highest limit of the resolver, so that a test sees the one of the plugin.
struct Patient(Value);

impl ConfigProvider for Patient {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

/// The plugin that a process of AM with this grant authority binds.
pub fn facts_plugin(
    db: &Arc<AmDbProvider>,
    grants: &Arc<PublishedGrantGuard>,
    timeout: Duration,
) -> Arc<dyn IdentityResolverPluginBackend> {
    let memberships = Arc::new(MembershipReadRepoImpl::new(Arc::clone(db)));
    let grants = Arc::clone(grants) as _;
    let reader = UserGroupReader::new(memberships, grants, timeout, Arc::new(NoopMetrics));
    Arc::new(FactsPlugin::new(reader))
}

/// The real gear of the Identity Resolver after its start, in a process that has
/// [`facts_plugin`] and nothing else.
pub async fn resolver(
    db: &Arc<AmDbProvider>,
    grants: &Arc<PublishedGrantGuard>,
    timeout: Duration,
) -> Arc<dyn IdentityResolverApi> {
    let (hub, registry) = (
        Arc::new(ClientHub::new()),
        Arc::new(MockTypesRegistry::new()),
    );
    registry.install(&hub);
    let instance = PluginV1::<IdentityResolverPluginSpecV1>::build_registration(
        "cf.test.identity.plugin.v1",
        "constructorfabric",
        0,
    );
    let (id, document) = instance.expect("an instance");
    registry.seed(id.as_ref(), document);
    let scope = ClientScope::gts_id(id.as_ref());
    hub.register_scoped(scope, facts_plugin(db, grants, timeout));

    let config = Patient(json!({ "config": { "plugin_timeout_ms": 25_000 } }));
    let ctx = GearCtx::new(
        "identity-resolver",
        Uuid::new_v4(),
        Arc::new(config),
        Arc::clone(&hub),
        CancellationToken::new(),
    );
    let gear = IdentityResolver::default();
    gear.init(&ctx).await.expect("init of the resolver");
    gear.post_init(&ctx)
        .await
        .expect("post_init of the resolver");
    // Each client has the hub, and the hub must not keep them alive: the
    // connections to the database would never be closed.
    hub.remove::<dyn IdentityDirectoryApi>();
    let resolver = hub.remove::<dyn IdentityResolverApi>();
    resolver.expect("the resolver has registered itself")
}

/// The groups that the resolver gives for the user.
pub async fn groups_of(
    resolver: &dyn IdentityResolverApi,
    tenant: Uuid,
    user: Uuid,
) -> Result<Vec<Uuid>, CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker();
    let user = UserRef::new(TenantId(tenant), UserId(user));
    let request = GetDirectGroupIdsRequest::new(user);
    let answer = resolver.get_direct_group_ids(ctx, request).await?;
    Ok(answer.group_ids.into_iter().map(|group| group.0).collect())
}

/// The state of the group and its mark `role_assignable`.
pub async fn state_of(
    resolver: &dyn IdentityResolverApi,
    tenant: Uuid,
    group: Uuid,
) -> Result<(UserGroupState, bool), CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker();
    let request = GetGroupStateRequest::new(TenantId(tenant), UserGroupId(group));
    let answer = resolver.get_group_state(ctx, request).await?;
    Ok((answer.state, answer.role_assignable))
}

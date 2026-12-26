//! A types registry, plugins and a metrics sink for the tests of the gear.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use identity_resolver_sdk::testing::{
    MockIdentityDirectory, MockIdentityResolver, TestDirectory, TestGroup, TestGroupInfo, TestUser,
    TestViewer,
};
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse,
    GroupInfo, IdentityDirectoryPluginBackend, IdentityDirectoryPluginSpecV1,
    IdentityResolverPluginBackend, IdentityResolverPluginSpecV1, IsUserInTenantRequest,
    IsUserInTenantResponse, TenantId, UserGroupId, UserId, UserInfo, UserRef,
};
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::{Operation, Outcome, ResolverMetrics};

pub const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0001));
pub const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce_0001));
pub const GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0001));

pub fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

pub fn direct() -> GetDirectGroupIdsRequest {
    GetDirectGroupIdsRequest::new(UserRef::new(TENANT, USER))
}

pub fn group_state() -> GetGroupStateRequest {
    GetGroupStateRequest::new(TENANT, GROUP)
}

/// A provider with one role-assignable group: [`USER`] is in it.
pub fn one_group() -> Arc<MockIdentityResolver> {
    let group = TestGroup::new(TENANT, GROUP, [USER]).role_assignable();
    Arc::new(MockIdentityResolver::new([group]))
}

// The identity directory.

/// Is in [`TENANT`] and hidden from [`VIEWER`].
pub const HIDDEN: UserId = UserId(Uuid::from_u128(0x000a_11ce_0002));
/// Is nobody.
pub const MISSING: UserId = UserId(Uuid::from_u128(0x000a_11ce_0003));
pub const HIDDEN_GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0002));
pub const NO_GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0003));

/// A part of every name.
pub const NAME: &str = "name-sentinel-77c1";

/// Somebody of [`TENANT`] who may look up and verify.
pub const VIEWER: TestViewer =
    TestViewer::new(Uuid::from_u128(0x51ee_0001), TENANT).with_verification();

/// Somebody of another tenant.
pub const STRANGER: TestViewer = TestViewer::new(
    Uuid::from_u128(0x51ee_0002),
    TenantId(Uuid::from_u128(0x7e4a_0002)),
)
.with_verification();

pub fn viewer() -> SecurityContext {
    VIEWER.context()
}

pub fn users(ids: &[UserId]) -> GetUsersRequest {
    GetUsersRequest::new(TENANT, ids.iter().copied())
}

pub fn groups(ids: &[UserGroupId]) -> GetGroupsRequest {
    GetGroupsRequest::new(TENANT, ids.iter().copied())
}

pub fn in_tenant(id: UserId) -> IsUserInTenantRequest {
    IsUserInTenantRequest::new(UserRef::new(TENANT, id))
}

/// [`USER`] with every name.
pub fn named_user() -> UserInfo {
    UserInfo::new(USER, TENANT)
        .with_username(format!("{NAME}-username"))
        .with_first_name(format!("{NAME}-first"))
        .with_last_name(format!("{NAME}-last"))
        .with_display_name(format!("{NAME}-shown"))
        .with_email(format!("{NAME}@example.com"))
}

/// A provider of records with one user and one group that can be seen, and one of each
/// that cannot.
pub fn records() -> Arc<MockIdentityDirectory> {
    let hidden = UserInfo::new(HIDDEN, TENANT).with_username(format!("{NAME}-hidden"));
    let group = |id| GroupInfo::new(id, TENANT, format!("{NAME}-group"));
    Arc::new(MockIdentityDirectory::new(
        TestDirectory::new()
            .with_users([
                named_user().into(),
                TestUser::new(hidden).hidden_from([&VIEWER]),
            ])
            .with_groups([
                group(GROUP).into(),
                TestGroupInfo::new(group(HIDDEN_GROUP)).hidden_from([&VIEWER]),
            ])
            .with_viewers([VIEWER, STRANGER]),
    ))
}

/// Publishes the plugin instance `segment` of the directory, and binds `plugin` to it.
pub fn add_directory(
    (hub, registry): &(Arc<ClientHub>, Arc<MockTypesRegistry>),
    segment: &str,
    vendor: &str,
    plugin: Arc<dyn IdentityDirectoryPluginBackend>,
) {
    let (id, content) =
        PluginV1::<IdentityDirectoryPluginSpecV1>::build_registration(segment, vendor, 0)
            .expect("a valid registration");
    registry.seed(id.as_ref(), content);
    let scope = ClientScope::gts_id(id.as_ref());
    hub.register_scoped::<dyn IdentityDirectoryPluginBackend>(scope, plugin);
}

/// A Hub with a types registry and `plugin` as the only plugin of the directory, of vendor
/// `acme`. There is no plugin for the complete facts.
pub fn hub_with_directory(plugin: Arc<dyn IdentityDirectoryPluginBackend>) -> Arc<ClientHub> {
    let platform = platform();
    add_directory(&platform, SEGMENT, "acme", plugin);
    platform.0
}

/// A Hub with a types registry.
pub fn platform() -> (Arc<ClientHub>, Arc<MockTypesRegistry>) {
    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);
    (hub, registry)
}

/// Publishes the plugin instance `segment` and returns its id.
pub fn publish(registry: &MockTypesRegistry, segment: &str, vendor: &str, priority: i16) -> String {
    let (id, content) =
        PluginV1::<IdentityResolverPluginSpecV1>::build_registration(segment, vendor, priority)
            .expect("a valid registration");
    registry.seed(id.as_ref(), content);
    id.as_ref().to_owned()
}

/// Binds `plugin` as the client of the instance `id`.
pub fn bind(hub: &ClientHub, id: &str, plugin: Arc<dyn IdentityResolverPluginBackend>) {
    hub.register_scoped::<dyn IdentityResolverPluginBackend>(ClientScope::gts_id(id), plugin);
}

/// The instance of the only plugin of [`hub_with`].
pub const SEGMENT: &str = "cf.test.mock_identity.plugin.v1";

/// A Hub with a types registry and `plugin` as the only plugin, of vendor `acme`.
pub fn hub_with(
    plugin: Arc<dyn IdentityResolverPluginBackend>,
) -> (Arc<ClientHub>, Arc<MockTypesRegistry>) {
    let (hub, registry) = platform();
    let id = publish(&registry, SEGMENT, "acme", 0);
    bind(&hub, &id, plugin);
    (hub, registry)
}

/// A plugin that gives no result.
#[derive(Debug, Clone, Copy)]
pub enum NoResult {
    Hangs,
    Panics,
}

impl NoResult {
    async fn never<T>(self) -> T {
        match self {
            Self::Hangs => std::future::pending().await,
            Self::Panics => panic!("{PANIC_TEXT}"),
        }
    }
}

/// The text of the panic of [`NoResult::Panics`].
pub const PANIC_TEXT: &str = "panic-sentinel-c3d9";

#[async_trait]
impl IdentityResolverPluginBackend for NoResult {
    async fn get_direct_group_ids(
        &self,
        _ctx: PlatformSecurityContext,
        _req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        self.never().await
    }

    async fn get_group_state(
        &self,
        _ctx: PlatformSecurityContext,
        _req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        self.never().await
    }
}

#[async_trait]
impl IdentityDirectoryPluginBackend for NoResult {
    async fn get_users(
        &self,
        _ctx: SecurityContext,
        _req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        self.never().await
    }

    async fn get_groups(
        &self,
        _ctx: SecurityContext,
        _req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError> {
        self.never().await
    }

    async fn is_user_in_tenant(
        &self,
        _ctx: SecurityContext,
        _req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        self.never().await
    }
}

/// How many captured lines have `needle`: exactly one.
pub fn one_line_with(needle: &str) -> impl Fn(&[&str]) -> Result<(), String> + '_ {
    move |lines| {
        let count = lines.iter().filter(|line| line.contains(needle)).count();
        if count == 1 {
            Ok(())
        } else {
            Err(format!("{count} lines with {needle:?}"))
        }
    }
}

/// Keeps the operation and the outcome of each call.
#[derive(Default)]
pub struct RecordedMetrics(Mutex<Vec<(Operation, Outcome)>>);

impl RecordedMetrics {
    pub fn calls(&self) -> Vec<(Operation, Outcome)> {
        self.0.lock().expect("metrics").clone()
    }
}

impl ResolverMetrics for RecordedMetrics {
    fn record_call(&self, operation: Operation, outcome: Outcome, _took: Duration) {
        self.0.lock().expect("metrics").push((operation, outcome));
    }
}

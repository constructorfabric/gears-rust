//! A whole process with AM, Resource Group and, if wanted, the Identity Resolver
//! and the gears of grant authorities, under the real `HostRuntime`.
//!
//! It registers gears of its own, so it is no part of `common`: a test binary
//! that needs it declares it with `#[path]`.

#![allow(
    dead_code,
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a test harness, and each binary uses its own part"
)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use account_management::AccountManagementGear;
use account_management::domain::user_group::grants::StoredGrantMode;
use account_management::infra::storage::repo_impl::{AmDbProvider, TenantRepoImpl};
use account_management_sdk::{
    AccountManagementClient, AssignmentPolicy, IdpPluginClient, IdpPluginSpecV1,
    UserGroupGrantGuard, UserGroupGrantGuardSpecV1,
};
use async_trait::async_trait;
use authz_resolver_sdk::AuthZResolverApi;
use figment::Figment;
use figment::providers::Serialized;
use gts::GtsSchema;
use identity_resolver::gear::IdentityResolver;
use identity_resolver_sdk::{
    IdentityDirectoryPluginSpecV1, IdentityResolverApi, IdentityResolverPluginSpecV1,
};
use resource_group::ResourceGroup;
use resource_group_sdk::models as rg;
use resource_group_sdk::{
    PlatformResourceGroupReadApi, ResourceGroupApi, ResourceGroupTenantCleanup,
    ResourceGroupTenantOwnership,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::contracts::DatabaseCapability;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use toolkit::registry::{GearRegistry, RegistryBuilder};
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit::{ClientHub, DependencyChecker, Gear, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::{ConnectOpts, DbManager, connect_db};
use toolkit_gts::{InventoryInstance, InventoryTypeSchema};
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use types_registry_sdk::{GtsId, GtsInstanceId};
use uuid::Uuid;

use crate::common::grant_authority::{TestGrantAuthority, guard_instance, stored_mode};
use crate::common::resolver::state_of;
use crate::common::{HARNESS_TENANT_TYPE_ID, Harness, groups, mock_policy};

const AM: &str = "account-management";
const RG: &str = "resource-group";
const RESOLVER: &str = "identity-resolver";
const AUTHORITY: &str = "test-grant-authority";
const OTHER_AUTHORITY: &str = "other-grant-authority";
const SILENT_RG: &str = "silent-resource-group";

/// The gear of a grant authority as the contracts describe it: it publishes the
/// guard before any `init`, binds the client in its own `init` and gets the
/// client of the Identity Resolver in `post_init`.
#[toolkit::gear(name = "test-grant-authority", gts_publication(entities = Self::guard))]
#[derive(Default)]
pub struct AuthorityGear {
    /// `None` for a gear that forgets to bind its client.
    client: Option<Arc<TestGrantAuthority>>,
    /// Whether AM was initialized before this gear.
    pub am_was_first: OnceLock<bool>,
    /// The HTTP status of the Identity Resolver in the `init` of this gear.
    pub resolver_in_init: OnceLock<u16>,
    /// The same in `post_init`.
    pub resolver_in_post_init: OnceLock<u16>,
}

/// What the Identity Resolver answers about a group that does not exist, as an
/// HTTP status.
pub async fn status_of_the_resolver(hub: &ClientHub) -> u16 {
    let resolver = hub.get::<dyn IdentityResolverApi>();
    let resolver = resolver.expect("the resolver has registered itself");
    let answer = state_of(&*resolver, Uuid::new_v4(), Uuid::new_v4()).await;
    answer.map_or_else(|err| err.status_code(), |_| 200)
}

/// The configuration of [`AuthorityGear`], because a publication has no access
/// to the gear itself.
#[derive(Default, serde::Deserialize)]
struct AuthorityConfig {
    policy: Option<AssignmentPolicy>,
}

impl AuthorityGear {
    fn guard(inputs: &GtsPublicationInputs<'_>) -> anyhow::Result<Vec<(GtsId, Value)>> {
        let config: AuthorityConfig = inputs.config_or_default()?;
        let policy = config.policy.expect("the test sets a policy");
        let (id, document) = guard_instance("guard", policy);
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for AuthorityGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let hub = ctx.client_hub();
        let am = hub.get::<dyn AccountManagementClient>();
        self.am_was_first.set(am.is_ok()).expect("one init");
        let resolver = status_of_the_resolver(&hub).await;
        self.resolver_in_init.set(resolver).expect("one init");
        if let Some(client) = &self.client {
            let guard: Arc<dyn UserGroupGrantGuard> = Arc::<TestGrantAuthority>::clone(client);
            let manifest = ctx.gts_publication_manifest()?;
            bind_plugin_instances::<UserGroupGrantGuardSpecV1, _>(
                &hub,
                manifest.documents(),
                &guard,
            )?;
        }
        Ok(())
    }

    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let hub = ctx.client_hub();
        let resolver = status_of_the_resolver(&hub).await;
        let once = self.resolver_in_post_init.set(resolver);
        once.expect("one post_init");
        if let Some(client) = &self.client {
            client.ask(hub.get::<dyn IdentityResolverApi>()?);
        }
        Ok(())
    }
}

/// A second authority in the same process.
#[toolkit::gear(name = "other-grant-authority", gts_publication(entities = Self::guard))]
#[derive(Default)]
struct OtherAuthorityGear;

impl OtherAuthorityGear {
    fn guard(_inputs: &GtsPublicationInputs<'_>) -> anyhow::Result<Vec<(GtsId, Value)>> {
        let (id, document) = guard_instance("other_guard", AssignmentPolicy::RosterIndependent);
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for OtherAuthorityGear {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Puts [`SilentResourceGroup`] into the place of every client of Resource
/// Group, before AM gets them.
#[toolkit::gear(name = "silent-resource-group")]
#[derive(Default)]
struct SilentRgGear(Arc<SilentResourceGroup>);

#[async_trait]
impl Gear for SilentRgGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let (hub, silent) = (ctx.client_hub(), &self.0);
        hub.register::<dyn ResourceGroupApi>(Arc::clone(silent) as _);
        hub.register::<dyn PlatformResourceGroupReadApi>(Arc::clone(silent) as _);
        hub.register::<dyn ResourceGroupTenantCleanup>(Arc::clone(silent) as _);
        hub.register::<dyn ResourceGroupTenantOwnership>(Arc::clone(silent) as _);
        Ok(())
    }
}

/// Counts the calls and never answers.
#[derive(Default)]
pub struct SilentResourceGroup(AtomicUsize);

impl SilentResourceGroup {
    pub fn calls(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    async fn hang<T>(&self) -> T {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }
}

macro_rules! silent {
    ($contract:ident: $($method:ident($($arg:ty),*) -> $answer:ty;)*) => {
        #[async_trait]
        impl $contract for SilentResourceGroup {
            $(
                async fn $method(&self, $(_: $arg),*) -> Result<$answer, CanonicalError> {
                    self.hang().await
                }
            )*
        }
    };
}

silent! { ResourceGroupApi:
    create_group(&SecurityContext, rg::CreateGroupRequest) -> rg::ResourceGroup;
    get_group(&SecurityContext, Uuid) -> rg::ResourceGroup;
    list_groups(&SecurityContext, &ODataQuery) -> Page<rg::ResourceGroup>;
    update_group(&SecurityContext, Uuid, rg::UpdateGroupRequest) -> rg::ResourceGroup;
    delete_group(&SecurityContext, Uuid) -> ();
    delete_group_cascade(&SecurityContext, Uuid) -> ();
    get_group_descendants(&SecurityContext, Uuid, &ODataQuery)
        -> Page<rg::ResourceGroupWithDepth>;
    get_group_ancestors(&SecurityContext, Uuid, &ODataQuery) -> Page<rg::ResourceGroupWithDepth>;
    add_membership(&SecurityContext, Uuid, &str, &str) -> rg::ResourceGroupMembership;
    remove_membership(&SecurityContext, Uuid, &str, &str) -> ();
    remove_resource_memberships(&SecurityContext, Uuid, &str, &str) -> ();
    list_memberships(&SecurityContext, &ODataQuery) -> Page<rg::ResourceGroupMembership>;
}

silent! { PlatformResourceGroupReadApi:
    get_group_descendants(&PlatformSecurityContext, Uuid, &ODataQuery)
        -> Page<rg::ResourceGroupWithDepth>;
    get_group_ancestors(&PlatformSecurityContext, Uuid, &ODataQuery)
        -> Page<rg::ResourceGroupWithDepth>;
    list_groups(&PlatformSecurityContext, &ODataQuery) -> Page<rg::ResourceGroup>;
    get_group(&PlatformSecurityContext, Uuid) -> rg::ResourceGroup;
    list_memberships(&PlatformSecurityContext, &ODataQuery) -> Page<rg::ResourceGroupMembership>;
}

silent! { ResourceGroupTenantCleanup:
    delete_tenant_groups(&PlatformSecurityContext, Uuid, &str) -> u64;
}

silent! { ResourceGroupTenantOwnership:
    has_blocking_groups(&PlatformSecurityContext, Uuid) -> bool;
}

/// The gear of the Identity Resolver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolverGear {
    Runs,
    Missing,
}

/// Where the types registry runs. It decides whether the registry has the GTS types
/// of the plugins of the Identity Resolver from the beginning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registry {
    /// It stores every type that is linked into its program, and AM links these.
    InThisProcess,
    /// It gets these types only from the gear of the resolver.
    Elsewhere,
}

/// A process with AM and, if wanted, the gears of grant authorities.
pub struct Process {
    /// The section `user_groups` of the configuration of AM.
    pub user_groups: Value,
    /// The section `retention` of the same.
    pub retention: Value,
    /// The section `identity_plugin` of the same.
    pub identity_plugin: Value,
    /// The section `gts_publication` of the same.
    pub gts_publication: Value,
    pub resolver: ResolverGear,
    pub registry: Registry,
    pub am_first: bool,
    pub authority: Option<Arc<AuthorityGear>>,
    pub policy: AssignmentPolicy,
    pub second_authority: bool,
    /// Knows the users. Without it AM finds no identity provider.
    pub idp: Option<Arc<dyn IdpPluginClient>>,
    /// Decides about every request in the process.
    pub authorization: Arc<dyn AuthZResolverApi>,
    /// More GTS types of other gears, with their schemas.
    pub types: Vec<(String, Value)>,
    /// Stands for Resource Group, whose own gear runs too.
    pub silent_rg: Option<Arc<SilentResourceGroup>>,
    /// Stops the process at any time.
    pub stop: CancellationToken,
}

impl Process {
    pub fn without_authority(mode: &str) -> Self {
        Self {
            user_groups: json!({ "grants": { "mode": mode } }),
            retention: json!({}),
            identity_plugin: json!({ "enabled": true }),
            gts_publication: json!({}),
            resolver: ResolverGear::Runs,
            registry: Registry::InThisProcess,
            am_first: false,
            authority: None,
            policy: AssignmentPolicy::RosterIndependent,
            second_authority: false,
            idp: None,
            authorization: mock_policy(),
            types: Vec::new(),
            silent_rg: None,
            stop: CancellationToken::new(),
        }
    }

    pub fn with_authority(mode: &str, client: Option<&Arc<TestGrantAuthority>>) -> Self {
        Self {
            authority: Some(Arc::new(AuthorityGear {
                client: client.map(Arc::clone),
                ..AuthorityGear::default()
            })),
            ..Self::without_authority(mode)
        }
    }
}

struct Config(HashMap<&'static str, Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        self.0.get(gear_name)
    }
}

/// The databases of the gears. They outlive a process.
pub struct Data {
    /// For `SQLite` files.
    directory: tempfile::TempDir,
    /// The database of AM, if it is not a `SQLite` file.
    am: Option<String>,
}

impl Data {
    pub fn new() -> Self {
        Self {
            directory: tempfile::tempdir().expect("temp dir"),
            am: None,
        }
    }

    /// AM has this empty database, and the other gears have `SQLite` files.
    pub fn with_am(dsn: String) -> Self {
        Self {
            am: Some(dsn),
            ..Self::new()
        }
    }

    fn dsn(&self, gear: &str) -> String {
        if let (AM, Some(dsn)) = (gear, &self.am) {
            return dsn.clone();
        }
        let file = self.directory.path().join(format!("{gear}.db"));
        format!("sqlite://{}?mode=rwc", file.display())
    }

    /// The database of AM, for the time between two processes.
    async fn am(&self) -> Harness {
        let db = connect_db(&self.dsn(AM), ConnectOpts::default())
            .await
            .expect("connect");
        let provider = Arc::new(AmDbProvider::new(db.clone()));
        Harness {
            repo: Arc::new(TenantRepoImpl::new(Arc::clone(&provider))),
            provider,
            outbox: groups::idle_outbox(db).await.expect("outbox"),
        }
    }

    /// Do `work` in the database of AM between two processes, and close it again.
    /// `SQLite` locks the file while a second pool is opened or closed, so no
    /// process may run then. `work` can run a process, from its start to its end.
    pub async fn in_am<T>(&self, work: impl AsyncFnOnce(&Harness) -> T) -> T {
        let harness = self.am().await;
        let done = work(&harness).await;
        harness.provider.db().close().await.expect("close");
        done
    }

    pub async fn stored_mode(&self) -> Option<StoredGrantMode> {
        self.in_am(async |am| stored_mode(&am.provider).await).await
    }

    /// Run the process until it is ready, and stop it. `Err` is the reason why
    /// it did not start.
    pub async fn run(&self, process: &Process) -> Result<(), String> {
        self.run_while(process, async |_| ()).await
    }

    /// Run the process, do `work` with its clients while it is ready, and stop
    /// it. `Err` is the reason why it did not start.
    ///
    /// The databases are closed when this returns, so the caller can open them
    /// again. A process that fails to start does not wait for its background
    /// tasks. In production it ends with them. Here they would close their
    /// connections some time later, and `SQLite` locks the file while they do.
    pub async fn run_while<T>(
        &self,
        process: &Process,
        work: impl AsyncFnOnce(&ClientHub) -> T,
    ) -> Result<T, String> {
        let hub = Arc::new(ClientHub::new());
        let registry = Arc::new(MockTypesRegistry::new());
        seed_types(&registry, process);
        for (id, schema) in &process.types {
            registry.seed(id, schema.clone());
        }
        registry.install(&hub);
        if let Some(idp) = &process.idp {
            registry.seed(HARNESS_TENANT_TYPE_ID, json!({ "type": "object" }));
            let segment = "cf.test.idp.plugin.v1";
            let instance = PluginV1::<IdpPluginSpecV1>::build_registration(segment, "cf", 1);
            let (id, document) = instance.expect("an instance");
            registry.seed(id.as_ref(), document);
            let scope = ClientScope::gts_id(id.as_ref());
            hub.register_scoped::<dyn IdpPluginClient>(scope, Arc::clone(idp));
        }
        hub.register::<dyn AuthZResolverApi>(Arc::clone(&process.authorization));

        let database = |gear: &str| json!({ "dsn": self.dsn(gear) });
        let databases = json!({ "gears": {
            AM: { "database": database(AM) },
            RG: { "database": database(RG) },
        } });
        let databases = Figment::new().merge(Serialized::defaults(databases));
        let databases = DbManager::from_figment(databases, self.directory.path().to_path_buf());
        let databases = Arc::new(databases.expect("databases"));
        let config = Config(HashMap::from([
            (
                AM,
                json!({ "config": {
                    "user_groups": process.user_groups,
                    "retention": process.retention,
                    "identity_plugin": process.identity_plugin,
                    "gts_publication": process.gts_publication,
                } }),
            ),
            (AUTHORITY, json!({ "config": { "policy": process.policy } })),
        ]));

        let cancel = process.stop.child_token();
        let runtime = HostRuntime::new(
            gears(process),
            Arc::new(config),
            DbOptions::Manager(Arc::clone(&databases)),
            Arc::clone(&hub),
            cancel.clone(),
            Uuid::new_v4(),
            None,
        );
        let readiness = hub.get::<DependencyChecker>().expect("readiness");
        let mut running = tokio::spawn(runtime.run_gear_phases());
        let started = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::select! {
                ended = &mut running => Err(ended.expect("join").expect_err("it does not stop")),
                () = async {
                    while !readiness.unresolved_deps().is_empty() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => Ok(()),
            }
        })
        .await
        .expect("it starts or fails in time");
        let done = match started {
            Ok(()) => {
                let done = work(&hub).await;
                cancel.cancel();
                running.await.expect("join").expect("a clean stop");
                Ok(done)
            }
            Err(err) => Err(format!("{err:#}")),
        };
        for gear in [AM, RG] {
            let db = databases.get(gear).await.expect("database");
            let db = db.expect("a configured database");
            db.close().await.expect("close");
        }
        done
    }
}

/// The plugins that AM publishes for the Identity Resolver, each with its GTS type:
/// the one for complete facts and the one for a viewer.
pub fn identity_plugins() -> [(GtsInstanceId, &'static str); 2] {
    let facts = "cf.builtin.account_management_identity_resolver.plugin.v1";
    let directory = "cf.builtin.account_management_identity_directory.plugin.v1";
    [
        (
            IdentityResolverPluginSpecV1::gts_make_instance_id(facts),
            IdentityResolverPluginSpecV1::TYPE_ID,
        ),
        (
            IdentityDirectoryPluginSpecV1::gts_make_instance_id(directory),
            IdentityDirectoryPluginSpecV1::TYPE_ID,
        ),
    ]
}

/// What the registry has before any gear publishes, see [`Registry`]. The real one
/// admits no instance without its type, and the fake one has to be told so.
fn seed_types(registry: &MockTypesRegistry, process: &Process) {
    let plugins = identity_plugins();
    for (instance, type_id) in &plugins {
        registry.depends_on(instance.as_ref(), type_id);
    }
    let of_the_resolver = |id: &str| plugins.iter().any(|(_, type_id)| *type_id == id);
    for entry in toolkit_gts::inventory::iter::<InventoryTypeSchema> {
        if process.registry == Registry::InThisProcess || !of_the_resolver(entry.type_id) {
            let schema = serde_json::from_str(&(entry.schema_fn)());
            registry.seed(entry.type_id, schema.expect("a schema"));
        }
    }
    for entry in toolkit_gts::inventory::iter::<InventoryInstance> {
        registry.seed(entry.instance_id, (entry.payload_fn)());
    }
}

/// The gears as `#[toolkit::gear]` registers them, without REST.
fn gears(process: &Process) -> GearRegistry {
    let mut gears = RegistryBuilder::default();
    let rg = Arc::new(ResourceGroup::default());
    gears.register_core_with_meta(RG, &[], Arc::clone(&rg) as Arc<dyn Gear>);
    gears.register_db_with_meta(RG, rg);

    // Not before AM and not after it: neither asks for the other. The authority
    // comes later than the resolver, so its `post_init` can get an answer.
    if process.resolver == ResolverGear::Runs {
        let resolver = Arc::new(IdentityResolver::default());
        gears.register_core_with_meta(RESOLVER, &[], Arc::clone(&resolver) as Arc<dyn Gear>);
        gears.register_gts_publication_with_meta(RESOLVER, resolver);
    }

    let mut before_am = vec![RG];
    if let Some(silent) = &process.silent_rg {
        before_am.push(SILENT_RG);
        let silent = Arc::new(SilentRgGear(Arc::clone(silent)));
        gears.register_core_with_meta(SILENT_RG, &[RG], silent as Arc<dyn Gear>);
    }
    if let Some(authority) = &process.authority {
        let after: &[&str] = if process.am_first {
            &[RESOLVER, AM]
        } else {
            &[RESOLVER]
        };
        if !process.am_first {
            before_am.push(AUTHORITY);
        }
        let authority = Arc::clone(authority);
        gears.register_core_with_meta(AUTHORITY, after, Arc::clone(&authority) as Arc<dyn Gear>);
        gears.register_gts_publication_with_meta(AUTHORITY, authority);
    }
    if process.second_authority {
        let other = Arc::new(OtherAuthorityGear);
        gears.register_core_with_meta(OTHER_AUTHORITY, &[], Arc::clone(&other) as Arc<dyn Gear>);
        gears.register_gts_publication_with_meta(OTHER_AUTHORITY, other);
    }

    let lifecycle = Arc::new(AccountManagementGear::default().into_gear());
    let am = lifecycle.inner_arc();
    gears.register_core_with_meta(AM, before_am.leak(), Arc::clone(&am) as Arc<dyn Gear>);
    gears.register_db_with_meta(AM, Arc::clone(&am) as Arc<dyn DatabaseCapability>);
    gears.register_gts_publication_with_meta(AM, am);
    gears.register_stateful_with_meta(AM, lifecycle);
    gears.build_topo_sorted().expect("gears")
}

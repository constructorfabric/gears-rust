//! The grant mode of user groups on `SQLite`: the store of the accepted mode,
//! the test grant authority, and the startup of AM under the real runtime
//! beside the gear of a grant authority.
//!
//! Every reason to refuse a start has its own test in
//! `infra/user_group/guard_tests.rs`. Here it is about the wiring.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use account_management::AccountManagementGear;
use account_management::domain::error::DomainError;
use account_management::domain::user_group::grants::{
    GrantAuthority, GrantMode, GrantModeRepo, GroupRef,
};
use account_management::domain::user_group::model::NewUserGroup;
use account_management::infra::storage::repo_impl::{
    AmDbProvider, GrantModeRepoImpl, TenantRepoImpl,
};
use account_management::infra::user_group::guard::PublishedGrantGuard;
use account_management_sdk::{
    AccountManagementClient, AssignmentPolicy, UserGroupGrantGuard, UserGroupGrantGuardSpecV1,
};
use async_trait::async_trait;
use authz_resolver_sdk::AuthZResolverApi;
use figment::Figment;
use figment::providers::Serialized;
use resource_group::ResourceGroup;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::config::ConfigProvider;
use toolkit::contracts::DatabaseCapability;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use toolkit::registry::{GearRegistry, RegistryBuilder};
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit::{ClientHub, DependencyChecker, Gear, GearCtx};
use toolkit_db::{ConnectOpts, DbManager, connect_db};
use toolkit_security::AccessScope;
use types_registry_sdk::GtsId;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use GrantMode::{Disabled, Required};
use common::grant_authority::{
    AssignError, Behavior, ROLE_NOT_ASSIGNABLE, TestGrantAuthority, assert_one_mode_is_left,
    guard_instance,
};
use common::groups::UnkeyedGroups;
use common::*;

const ADMIN: Uuid = Uuid::from_u128(0xCAFE);
const USER: Uuid = Uuid::from_u128(0xA11CE);

// ---------------------------------------------------------------------
// The stored mode
// ---------------------------------------------------------------------

async fn create_group(harness: &Harness, tenant_id: Uuid, name: &str) -> GroupRef {
    let group = NewUserGroup {
        tenant_id,
        id: Uuid::new_v4(),
        name: name.to_owned(),
    };
    UnkeyedGroups::new(&harness.provider, &harness.outbox)
        .create(&AccessScope::for_tenant(tenant_id), &group)
        .await
        .expect("create");
    GroupRef {
        tenant_id,
        group_id: group.id,
    }
}

#[tokio::test]
async fn the_mode_changes_only_from_the_expected_one() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let modes = GrantModeRepoImpl::new(Arc::clone(&harness.provider));
    assert_eq!(modes.load().await.expect("load"), None);
    assert!(
        !modes.change(Required, Disabled).await.expect("change"),
        "there is no mode to change yet"
    );

    let first = modes.store_first(Disabled).await.expect("store");
    let second = modes.store_first(Required).await.expect("store");
    assert_eq!((first, second), (Disabled, Disabled), "the first one stays");

    assert!(!modes.change(Required, Disabled).await.expect("change"));
    assert_eq!(modes.load().await.expect("load"), Some(Disabled));
    assert!(modes.change(Disabled, Required).await.expect("change"));
    assert_eq!(modes.load().await.expect("load"), Some(Required));
}

#[tokio::test]
async fn the_groups_of_all_tenants_are_read_page_by_page() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let (root, child) = (Uuid::new_v4(), Uuid::new_v4());
    seed_root(&harness, root).await;
    seed_active_child(&harness, child, root, "child", 1).await;
    let mut stored = Vec::new();
    for n in 0..501 {
        let tenant = if n % 2 == 0 { root } else { child };
        stored.push(create_group(&harness, tenant, &format!("group {n}")).await);
    }
    let modes = GrantModeRepoImpl::new(Arc::clone(&harness.provider));

    let mut read = Vec::new();
    let mut pages = 0;
    while let page = modes
        .groups_after(read.last().map(|group: &GroupRef| group.group_id))
        .await
        .expect("page")
        && !page.is_empty()
    {
        read.extend(page);
        pages += 1;
        assert!(pages <= 2, "the walk ends");
    }

    assert_eq!(pages, 2);
    stored.sort_unstable_by_key(|group| group.group_id);
    read.sort_unstable_by_key(|group| group.group_id);
    assert_eq!(read, stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_processes_that_change_the_mode_at_once_end_with_one_mode() {
    for (stored, configured) in [
        (None, [Required, Disabled]),
        (None, [Required, Required]),
        (Some(Disabled), [Required, Required]),
        (Some(Required), [Disabled, Disabled]),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
        if let Some(mode) = stored {
            let modes = GrantModeRepoImpl::new(Arc::clone(&harness.provider));
            modes.store_first(mode).await.expect("store");
        }

        assert_one_mode_is_left(&harness.provider, stored, configured).await;
    }
}

// ---------------------------------------------------------------------
// The test authority behind the port of AM
// ---------------------------------------------------------------------

const OWNER: &str = "owner";
const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0xB);

/// AM in mode `required` with this authority.
async fn admitting(authority: &Arc<TestGrantAuthority>) -> PublishedGrantGuard {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let modes = GrantModeRepoImpl::new(Arc::clone(&harness.provider));
    let hub = ClientHub::new();
    authority.bind(&hub, "guard");
    let grants = PublishedGrantGuard::new(
        Required,
        Duration::from_millis(100),
        vec![authority.instance("guard")],
    );
    grants.start(&hub, &modes).await.expect("start");
    grants
}

#[tokio::test]
async fn only_who_may_assign_the_roles_of_a_group_may_add_a_member() {
    let authority = TestGrantAuthority::for_every_group();
    let other_admin = Uuid::new_v4();
    authority.allow(other_admin, OWNER);
    let grants = admitting(&authority).await;
    let add = |admin| {
        let grants = &grants;
        async move {
            let ctx = ctx_for_with_subject(TENANT, admin);
            grants.admit_addition(&ctx, TENANT, GROUP, USER).await
        }
    };
    add(ADMIN).await.expect("the group has no role yet");

    authority
        .assign(other_admin, TENANT, GROUP, OWNER)
        .await
        .expect("assign");

    add(other_admin).await.expect("may assign the role");
    let err = add(ADMIN).await.expect_err("may not assign the role");
    assert!(
        matches!(&err, DomainError::UserGroupGrantRefused { reason, .. } if reason == ROLE_NOT_ASSIGNABLE),
        "{err:?}"
    );
    assert_eq!(
        authority.assign(ADMIN, TENANT, GROUP, OWNER).await,
        Err(AssignError::NotAllowed),
        "the same decision as for a new member"
    );
}

#[tokio::test]
async fn a_reservation_blocks_the_deletion_before_it_gives_a_role() {
    let authority = TestGrantAuthority::for_every_group();
    authority.allow(ADMIN, OWNER);
    let grants = admitting(&authority).await;
    let blocked = || async { grants.blocks_deletion(TENANT, GROUP).await.expect("answer") };
    assert!(!blocked().await);

    let reservation = authority
        .reserve(ADMIN, TENANT, GROUP, OWNER)
        .expect("reserve");
    assert!(blocked().await);
    assert!(authority.roles_of(TENANT, GROUP).is_empty());

    authority.activate(reservation).await.expect("activate");
    assert!(blocked().await);
    assert_eq!(authority.roles_of(TENANT, GROUP), [OWNER]);

    authority.revoke(reservation);
    assert!(!blocked().await);
}

/// AM refuses a group that is being deleted, and then no role may stay. If AM
/// does not answer, the reservation stays and blocks the deletion.
#[tokio::test]
async fn a_role_becomes_active_only_after_a_yes() {
    for (answer, expected, still_blocked) in [
        (Ok(false), AssignError::GroupNotEligible, false),
        (
            Err("timeout".to_owned()),
            AssignError::NoAnswer("timeout".to_owned()),
            true,
        ),
    ] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let authority =
            TestGrantAuthority::new(AssignmentPolicy::RosterIndependent, move |tenant, group| {
                seen.lock().unwrap().push((tenant, group));
                let answer = answer.clone();
                async move { answer }
            });
        authority.allow(ADMIN, OWNER);

        let assigned = authority.assign(ADMIN, TENANT, GROUP, OWNER).await;

        assert_eq!(assigned, Err(expected));
        assert_eq!(*asked.lock().unwrap(), [(TENANT, GROUP)]);
        assert!(authority.roles_of(TENANT, GROUP).is_empty());
        let blocked = authority.has_blocking_assignments(TENANT, GROUP).await;
        assert_eq!(blocked, Ok(still_blocked));
    }
}

#[tokio::test]
async fn a_failing_and_a_hanging_authority_permit_nothing() {
    let authority = TestGrantAuthority::for_every_group();
    let grants = admitting(&authority).await;
    for behavior in [Behavior::Fail, Behavior::Hang] {
        authority.behave(behavior);

        let added = grants
            .admit_addition(&ctx_for(TENANT), TENANT, GROUP, USER)
            .await;
        let blocked = grants.blocks_deletion(TENANT, GROUP).await;

        for err in [added.err(), blocked.err()] {
            assert!(
                matches!(err, Some(DomainError::ServiceUnavailable { .. })),
                "{behavior:?}: {err:?}"
            );
        }
    }
    assert_eq!(authority.questions(), 4);
}

// ---------------------------------------------------------------------
// Startup under the runtime
// ---------------------------------------------------------------------

const AM: &str = "account-management";
const RG: &str = "resource-group";
const AUTHORITY: &str = "test-grant-authority";
const OTHER_AUTHORITY: &str = "other-grant-authority";

/// The gear of a grant authority as the contract describes it: it publishes the
/// guard before any `init` and binds the client in its own `init`.
#[toolkit::gear(name = "test-grant-authority", gts_publication(entities = Self::guard))]
#[derive(Default)]
struct AuthorityGear {
    /// `None` for a gear that forgets to bind its client.
    client: Option<Arc<TestGrantAuthority>>,
    /// Whether AM was initialized before this gear.
    am_was_first: OnceLock<bool>,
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

/// A process with AM and, if wanted, the gears of grant authorities.
struct Process {
    /// The section `user_groups` of the configuration of AM.
    user_groups: Value,
    am_first: bool,
    authority: Option<Arc<AuthorityGear>>,
    policy: AssignmentPolicy,
    second_authority: bool,
}

impl Process {
    fn without_authority(mode: &str) -> Self {
        Self {
            user_groups: json!({ "grants": { "mode": mode } }),
            am_first: false,
            authority: None,
            policy: AssignmentPolicy::RosterIndependent,
            second_authority: false,
        }
    }

    fn with_authority(mode: &str, client: Option<&Arc<TestGrantAuthority>>) -> Self {
        Self {
            authority: Some(Arc::new(AuthorityGear {
                client: client.map(Arc::clone),
                am_was_first: OnceLock::new(),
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
struct Data(tempfile::TempDir);

impl Data {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("temp dir"))
    }

    fn dsn(&self, gear: &str) -> String {
        let file = self.0.path().join(format!("{gear}.db"));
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

    async fn stored_mode(&self) -> Option<GrantMode> {
        let modes = GrantModeRepoImpl::new(self.am().await.provider);
        modes.load().await.expect("load")
    }

    /// Run the process until it is ready, and stop it. `Err` is the reason why
    /// it did not start.
    ///
    /// The databases are closed when this returns, so the caller can open them
    /// again. A process that fails to start does not wait for its background
    /// tasks. In production it ends with them. Here they would close their
    /// connections some time later, and `SQLite` locks the file while they do.
    async fn run(&self, process: &Process) -> Result<(), String> {
        let hub = Arc::new(ClientHub::new());
        let registry = Arc::new(MockTypesRegistry::new());
        registry.seed_inventory();
        registry.install(&hub);
        hub.register::<dyn AuthZResolverApi>(mock_policy());

        let database = |gear: &str| json!({ "dsn": self.dsn(gear) });
        let databases = json!({ "gears": {
            AM: { "database": database(AM) },
            RG: { "database": database(RG) },
        } });
        let databases = Figment::new().merge(Serialized::defaults(databases));
        let databases = DbManager::from_figment(databases, self.0.path().to_path_buf());
        let databases = Arc::new(databases.expect("databases"));
        let config = Config(HashMap::from([
            (
                AM,
                json!({ "config": { "user_groups": process.user_groups } }),
            ),
            (AUTHORITY, json!({ "config": { "policy": process.policy } })),
        ]));

        let cancel = CancellationToken::new();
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
        if started.is_ok() {
            cancel.cancel();
            running.await.expect("join").expect("a clean stop");
        }
        for gear in [AM, RG] {
            let db = databases.get(gear).await.expect("database");
            let db = db.expect("a configured database");
            db.close().await.expect("close");
        }
        started.map_err(|err| format!("{err:#}"))
    }
}

/// The gears as `#[toolkit::gear]` registers them, without REST.
fn gears(process: &Process) -> GearRegistry {
    let mut gears = RegistryBuilder::default();
    let rg = Arc::new(ResourceGroup::default());
    gears.register_core_with_meta(RG, &[], Arc::clone(&rg) as Arc<dyn Gear>);
    gears.register_db_with_meta(RG, rg);

    let mut before_am: &[&str] = &[RG];
    if let Some(authority) = &process.authority {
        let after: &[&str] = if process.am_first { &[AM] } else { &[] };
        if !process.am_first {
            before_am = &[RG, AUTHORITY];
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
    gears.register_core_with_meta(AM, before_am, Arc::clone(&am) as Arc<dyn Gear>);
    gears.register_db_with_meta(AM, Arc::clone(&am) as Arc<dyn DatabaseCapability>);
    gears.register_gts_publication_with_meta(AM, am);
    gears.register_stateful_with_meta(AM, lifecycle);
    gears.build_topo_sorted().expect("gears")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn required_starts_in_both_initialization_orders() {
    for am_first in [true, false] {
        let data = Data::new();
        let authority = TestGrantAuthority::for_every_group();
        let process = Process {
            am_first,
            ..Process::with_authority("required", Some(&authority))
        };

        data.run(&process).await.expect("start");

        let gear = process.authority.expect("the gear");
        assert_eq!(gear.am_was_first.get(), Some(&am_first));
        assert_eq!(data.stored_mode().await, Some(Required));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn required_does_not_start_with_the_wrong_authority() {
    let authority = TestGrantAuthority::for_every_group();
    for (process, reason) in [
        (
            Process::without_authority("required"),
            "no grant guard is published",
        ),
        (Process::with_authority("required", None), "no client"),
        (
            Process {
                second_authority: true,
                ..Process::with_authority("required", Some(&authority))
            },
            "2 grant guards",
        ),
        (
            Process {
                policy: AssignmentPolicy::RosterDependent,
                ..Process::with_authority("required", Some(&authority))
            },
            "depends on the roster",
        ),
    ] {
        let data = Data::new();

        let err = data.run(&process).await.expect_err(reason);

        assert!(err.contains(reason), "{reason}: {err}");
        assert_eq!(data.stored_mode().await, None);
    }
}

/// A deployment that says nothing about user groups starts as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_configuration_starts_with_grants_off() {
    let data = Data::new();
    let process = Process {
        user_groups: json!({}),
        ..Process::without_authority("")
    };

    data.run(&process).await.expect("start");

    assert_eq!(data.stored_mode().await, Some(Disabled));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_assignment_stops_a_start_that_would_switch_grants_off() {
    for am_first in [true, false] {
        assert_a_live_assignment_keeps_grants_on(am_first).await;
    }
}

async fn assert_a_live_assignment_keeps_grants_on(am_first: bool) {
    let data = Data::new();
    let authority = TestGrantAuthority::for_every_group();
    authority.allow(ADMIN, OWNER);
    let with_authority = |mode| Process {
        am_first,
        ..Process::with_authority(mode, Some(&authority))
    };
    data.run(&with_authority("required")).await.expect("start");
    let harness = data.am().await;
    let tenant = Uuid::new_v4();
    seed_root(&harness, tenant).await;
    create_group(&harness, tenant, "Without a role").await;
    let group = create_group(&harness, tenant, "Owners").await.group_id;
    let assignment = authority
        .assign(ADMIN, tenant, group, OWNER)
        .await
        .expect("assign");

    let alone = data.run(&Process::without_authority("disabled")).await;
    let assigned = data.run(&with_authority("disabled")).await;

    let alone = alone.expect_err("nobody can tell that no role is left");
    assert!(alone.contains("no grant guard is published"), "{alone}");
    let assigned = assigned.expect_err("a role is left");
    assert!(assigned.contains(&group.to_string()), "{assigned}");
    assert_eq!(data.stored_mode().await, Some(Required));

    authority.revoke(assignment);
    data.run(&with_authority("disabled")).await.expect("start");
    assert_eq!(data.stored_mode().await, Some(Disabled));

    // From now on AM needs no authority, and grants can come back.
    data.run(&Process::without_authority("disabled"))
        .await
        .expect("start");
    data.run(&with_authority("required")).await.expect("start");
    assert_eq!(data.stored_mode().await, Some(Required));
}

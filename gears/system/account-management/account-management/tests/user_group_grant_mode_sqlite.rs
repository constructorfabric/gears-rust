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

use account_management::domain::error::DomainError;
use account_management::domain::user_group::grants::{
    GrantAuthority, GrantMode, GrantModeRepo, GroupRef, StoredGrantMode,
};
use account_management::domain::user_group::model::NewUserGroup;
use account_management::infra::storage::repo_impl::{
    AmDbProvider, GrantModeRepoImpl, TenantRepoImpl,
};
use account_management::infra::user_group::guard::PublishedGrantGuard;
use account_management::{AccountManagementGear, Migrator};
use account_management_sdk::{
    AccountManagementClient, AssignmentPolicy, UserGroupGrantGuard, UserGroupGrantGuardSpecV1,
};
use async_trait::async_trait;
use authz_resolver_sdk::AuthZResolverApi;
use figment::Figment;
use figment::providers::Serialized;
use resource_group::ResourceGroup;
use sea_orm_migration::{MigratorTrait, SchemaManager};
use serde_json::{Value, json};
use tokio::sync::oneshot;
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

use StoredGrantMode::{Closing, Disabled, Required};
use common::grant_authority::{
    AssignError, Behavior, ROLE_NOT_ASSIGNABLE, Race, TestGrantAuthority,
    assert_a_group_without_a_mode_is_checked, assert_one_mode_is_left,
    assert_the_mode_changes_only_from_what_was_read, guard_instance, races, start_beside,
    store_mode, stored_mode,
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
    assert_the_mode_changes_only_from_what_was_read(&modes).await;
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
    for Race {
        stored,
        with_group,
        configured,
    } in races()
    {
        let dir = tempfile::tempdir().expect("temp dir");
        let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
        if with_group {
            let tenant = Uuid::new_v4();
            seed_root(&harness, tenant).await;
            create_group(&harness, tenant, "Group").await;
        }
        if let Some(mode) = stored {
            store_mode(&harness.provider, mode).await;
        }

        assert_one_mode_is_left(&harness.provider, stored, configured).await;
    }
}

// ---------------------------------------------------------------------
// The change from `required` to `disabled`
// ---------------------------------------------------------------------

/// Processes of AM and an authority that asks them before it activates a role.
/// `required` is stored, and there is one group.
struct Deployment {
    harness: Harness,
    authority: Arc<TestGrantAuthority>,
    tenant: Uuid,
    group: Uuid,
}

impl Deployment {
    async fn new() -> Arc<Self> {
        let harness = setup_sqlite().await.expect("setup_sqlite");
        let tenant = Uuid::new_v4();
        seed_root(&harness, tenant).await;
        let group = create_group(&harness, tenant, "Group").await.group_id;
        let authority = TestGrantAuthority::over(&harness.provider);
        authority.allow(ADMIN, OWNER);
        let deployment = Self {
            harness,
            authority,
            tenant,
            group,
        };
        deployment.start(GrantMode::Required).await.expect("start");
        Arc::new(deployment)
    }

    async fn start(&self, mode: GrantMode) -> Result<(), String> {
        let started = start_beside(&self.authority, &self.harness.provider, mode);
        started.await.map(drop)
    }

    async fn stored_mode(&self) -> Option<StoredGrantMode> {
        stored_mode(&self.harness.provider).await
    }

    fn reserve(&self) -> Uuid {
        let reserved = self
            .authority
            .reserve(ADMIN, self.tenant, self.group, OWNER);
        reserved.expect("reserve")
    }

    fn roles(&self) -> Vec<String> {
        self.authority.roles_of(self.tenant, self.group)
    }

    /// A start with `disabled` that ends for the assignment on the group.
    async fn assert_switch_is_refused(&self) {
        let refused = self.start(GrantMode::Disabled).await;
        let refused = refused.expect_err("an assignment is left");
        assert!(refused.contains(&self.group.to_string()), "{refused}");
        assert_eq!(self.stored_mode().await, Some(Required));
    }
}

/// AM has said yes to the authority, and the switch begins before the authority
/// activates the role.
#[tokio::test]
async fn an_assignment_that_was_reserved_before_closing_is_found() {
    let d = Deployment::new().await;
    let reservation = d.reserve();
    let switching = Arc::clone(&d);
    d.authority
        .before_activation(async move { switching.assert_switch_is_refused().await });

    let activated = d.authority.activate(reservation).await;

    activated.expect("grants are on again");
    assert_eq!(d.roles(), [OWNER]);
    d.assert_switch_is_refused().await;
}

/// The guard has already said that the group has no assignment. What is reserved
/// now would not be found any more.
#[tokio::test]
async fn an_assignment_that_was_reserved_after_closing_never_becomes_active() {
    let d = Deployment::new().await;
    let (reserved, reservation) = oneshot::channel();
    let assigning = Arc::clone(&d);
    d.authority.during_check(async move {
        let d = assigning;
        assert_eq!(d.stored_mode().await, Some(Closing));
        let reservation = d.reserve();
        let refused = d.authority.activate(reservation).await;
        assert!(
            matches!(refused, Err(AssignError::NoAnswer(_))),
            "{refused:?}"
        );
        assert!(d.roles().is_empty());
        reserved.send(reservation).expect("the test waits for it");
    });

    d.start(GrantMode::Disabled).await.expect("start");

    assert_eq!(d.stored_mode().await, Some(Disabled));
    let reservation = reservation.await.expect("reserved");
    let refused = d.authority.activate(reservation).await;
    assert_eq!(refused, Err(AssignError::GroupNotEligible));
    assert!(d.roles().is_empty());
}

/// Somebody starts a process with `required` during the check, a role is
/// assigned, and another process begins to switch grants off. The first check
/// knows nothing of the role, although `closing` is stored as before.
#[tokio::test]
async fn a_check_does_not_count_when_grants_came_back_in_between() {
    let d = Deployment::new().await;
    let elsewhere = Arc::clone(&d);
    d.authority.during_check(async move {
        let d = elsewhere;
        d.start(GrantMode::Required).await.expect("start");
        let assigned = d.authority.assign(ADMIN, d.tenant, d.group, OWNER).await;
        assigned.expect("assign");
        store_mode(&d.harness.provider, Closing).await;
    });

    let started = d.start(GrantMode::Disabled).await;

    let err = started.expect_err("the check is out of date");
    assert!(err.contains("start again"), "{err}");
    assert_eq!(d.stored_mode().await, Some(Closing));
    d.assert_switch_is_refused().await;
}

/// The process dies while it waits for the guard.
#[tokio::test]
async fn a_start_after_a_death_during_the_switch_settles_the_mode() {
    for (configured, left) in [
        (GrantMode::Required, Required),
        (GrantMode::Disabled, Disabled),
    ] {
        let d = Deployment::new().await;
        let (asked, was_asked) = oneshot::channel();
        d.authority.during_check(async move {
            asked.send(()).expect("the test waits for it");
            std::future::pending::<()>().await;
        });
        let dying = Arc::clone(&d);
        let process = tokio::spawn(async move { dying.start(GrantMode::Disabled).await });
        was_asked.await.expect("the guard was asked");
        process.abort();
        assert!(process.await.expect_err("aborted").is_cancelled());
        assert_eq!(d.stored_mode().await, Some(Closing));

        d.start(configured).await.expect("start");

        assert_eq!(d.stored_mode().await, Some(left));
        let assigned = d.authority.assign(ADMIN, d.tenant, d.group, OWNER).await;
        assert_eq!(assigned.is_ok(), left == Required, "{assigned:?}");
    }
}

/// The migration was rolled back and repeated, so the mode is gone and the
/// groups are not.
#[tokio::test]
async fn groups_are_checked_after_m0012_was_repeated() {
    let dir = tempfile::tempdir().expect("temp dir");
    let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
    let tenant = Uuid::new_v4();
    seed_root(&harness, tenant).await;
    let group = create_group(&harness, tenant, "Group").await.group_id;
    store_mode(&harness.provider, Required).await;

    let dsn = format!("sqlite://{}", dir.path().join("am.db").display());
    let conn = sea_orm::Database::connect(&dsn).await.expect("connect");
    let manager = SchemaManager::new(&conn);
    let m0012 = Migrator::migrations().remove(11);
    assert_eq!(m0012.name(), "m0012_create_user_group_memberships");
    m0012.down(&manager).await.expect("down");
    m0012.up(&manager).await.expect("up again");
    conn.close().await.expect("close");

    assert_a_group_without_a_mode_is_checked(&harness.provider, tenant, group).await;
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
        GrantMode::Required,
        Duration::from_millis(100),
        vec![authority.instance("guard")],
    );
    let never = CancellationToken::new();
    grants.start(&hub, &modes, &never).await.expect("start");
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
    /// Stops the process at any time.
    stop: CancellationToken,
}

impl Process {
    fn without_authority(mode: &str) -> Self {
        Self {
            user_groups: json!({ "grants": { "mode": mode } }),
            am_first: false,
            authority: None,
            policy: AssignmentPolicy::RosterIndependent,
            second_authority: false,
            stop: CancellationToken::new(),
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

    async fn stored_mode(&self) -> Option<StoredGrantMode> {
        stored_mode(&self.am().await.provider).await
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

/// The operator stops the process while it asks about the groups.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_startup_that_is_stopped_while_it_switches_grants_off_leaves_them_on() {
    let data = Data::new();
    let authority = TestGrantAuthority::for_every_group();
    let required = Process::with_authority("required", Some(&authority));
    data.run(&required).await.expect("start");
    let harness = data.am().await;
    let tenant = Uuid::new_v4();
    seed_root(&harness, tenant).await;
    create_group(&harness, tenant, "Group").await;
    let disabled = Process::with_authority("disabled", Some(&authority));
    let stop = disabled.stop.clone();
    authority.during_check(async move {
        stop.cancel();
        std::future::pending::<()>().await;
    });

    let stopped = data.run(&disabled).await;

    let err = stopped.expect_err("it did not start");
    assert!(err.contains("cancelled"), "{err}");
    assert_eq!(data.stored_mode().await, Some(Required));
}

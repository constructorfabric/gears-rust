//! A grant authority for tests: it assigns roles to user groups and answers the
//! questions of AM about them.
//!
//! It keeps everything in memory and follows the order that the contract asks
//! for, see `account_management_sdk::user_group_grant`:
//!
//! 1. [`TestGrantAuthority::reserve`] stores an inert reservation, which blocks
//!    the deletion of the group from then on.
//! 2. [`TestGrantAuthority::activate`] asks AM whether the group can get a role.
//!    Only a yes turns the reservation into an assignment. A no removes it, and
//!    without an answer it stays a reservation. As soon as a process of AM runs
//!    beside the authority, the question goes to its real reader, see
//!    [`TestGrantAuthority::ask`].
//!
//! [`TestGrantAuthority::assign`] does both. A test that needs something to
//! happen in between calls them one by one.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management::domain::error::DomainError;
use account_management::domain::ports::metrics::NoopMetrics;
use account_management::domain::user_group::grants::{
    AssignmentCheck, GrantMode, GrantModeError, GrantModeRecord, GrantModeRepo, GroupRef,
    StoredGrantMode, settle_mode,
};
use account_management::domain::user_group::reader::UserGroupReader;
use account_management::infra::storage::repo_impl::{
    AmDbProvider, GrantModeRepoImpl, MembershipReadRepoImpl,
};
use account_management::infra::user_group::guard::PublishedGrantGuard;
use account_management_sdk::{
    AssignmentPolicy, MemberAddition, UserGroupGrantGuard, UserGroupGrantGuardError,
    UserGroupGrantGuardSpecV1,
};
use async_trait::async_trait;
use identity_resolver_sdk::{PlatformUserGroupReadApi, TenantId, UserGroupId};
use serde_json::Value;
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry_sdk::GtsInstanceId;
use uuid::Uuid;

/// The reason of [`TestGrantAuthority`] for a refused member.
pub const ROLE_NOT_ASSIGNABLE: &str = "ROLE_NOT_ASSIGNABLE";

/// How the authority treats the questions of AM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Behavior {
    #[default]
    Answer,
    /// It says that it cannot decide.
    Fail,
    /// It never answers.
    Hang,
}

/// Why a role was not assigned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignError {
    /// The caller may not assign this role.
    NotAllowed,
    /// AM said that the group cannot get a role. The reservation is gone.
    GroupNotEligible,
    /// AM gave no answer. The reservation stays.
    NoAnswer(String),
}

type Eligibility = Pin<Box<dyn Future<Output = Result<bool, String>> + Send>>;

/// The question to AM whether a group can get a role, by tenant and group.
type Question = Arc<dyn Fn(Uuid, Uuid) -> Eligibility + Send + Sync>;

/// Something that a test lets happen while AM waits for an answer.
pub type Meanwhile = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A decision of the authority about a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The group has got a role.
    Assigned,
    /// A new member was allowed.
    Admitted,
    /// A new member was refused.
    Refused,
}

struct Assignment {
    id: Uuid,
    tenant_id: Uuid,
    group_id: Uuid,
    role: String,
    /// `false` for a reservation.
    active: bool,
}

#[derive(Default)]
struct State {
    behavior: Behavior,
    /// Who may assign which role.
    rights: HashSet<(Uuid, String)>,
    assignments: Vec<Assignment>,
    questions: usize,
    /// Every decision with its group, in order.
    decisions: Vec<(Uuid, Decision)>,
    meanwhile: VecDeque<Meanwhile>,
    /// As `meanwhile`, for the question about assignments.
    during_check: VecDeque<Meanwhile>,
    /// As `meanwhile`, for the answer of AM about a group.
    before_activation: VecDeque<Meanwhile>,
}

pub struct TestGrantAuthority {
    policy: AssignmentPolicy,
    eligible: Mutex<Question>,
    state: Mutex<State>,
}

impl TestGrantAuthority {
    /// `eligible` stands for the question to AM whether a group can get a role,
    /// until there is an AM to [`Self::ask`].
    pub fn new<F, A>(policy: AssignmentPolicy, eligible: F) -> Arc<Self>
    where
        F: Fn(Uuid, Uuid) -> A + Send + Sync + 'static,
        A: Future<Output = Result<bool, String>> + Send + 'static,
    {
        Arc::new(Self {
            policy,
            eligible: Mutex::new(Arc::new(move |tenant_id, group_id| {
                Box::pin(eligible(tenant_id, group_id))
            })),
            state: Mutex::default(),
        })
    }

    /// From now on ask this reader, as the gear of an authority does after it
    /// has resolved it in `post_init`.
    pub fn ask(&self, am: Arc<dyn PlatformUserGroupReadApi>) {
        *self.eligible.lock().unwrap() = Arc::new(move |tenant_id, group_id| {
            let am = Arc::clone(&am);
            Box::pin(async move {
                let ctx = PlatformSecurityContext::outbound_marker();
                am.validate_group_principal(&ctx, TenantId(tenant_id), UserGroupId(group_id))
                    .await
                    .map_err(|err| err.to_string())
            })
        });
    }

    /// A sound authority for tests in which every group can get a role.
    pub fn for_every_group() -> Arc<Self> {
        Self::new(AssignmentPolicy::RosterIndependent, |_, _| async {
            Ok(true)
        })
    }

    /// A sound authority that assigns no role before an AM runs beside it.
    pub fn without_am() -> Arc<Self> {
        Self::new(AssignmentPolicy::RosterIndependent, |_, _| async {
            Err("AM does not run".to_owned())
        })
    }

    pub fn behave(&self, behavior: Behavior) {
        self.state.lock().unwrap().behavior = behavior;
    }

    /// Let `admin` assign `role` to any group.
    pub fn allow(&self, admin: Uuid, role: &str) {
        let right = (admin, role.to_owned());
        self.state.lock().unwrap().rights.insert(right);
    }

    /// Store a reservation and return its id.
    pub fn reserve(
        &self,
        admin: Uuid,
        tenant_id: Uuid,
        group_id: Uuid,
        role: &str,
    ) -> Result<Uuid, AssignError> {
        let mut state = self.state.lock().unwrap();
        if !state.rights.contains(&(admin, role.to_owned())) {
            return Err(AssignError::NotAllowed);
        }
        let id = Uuid::new_v4();
        state.assignments.push(Assignment {
            id,
            tenant_id,
            group_id,
            role: role.to_owned(),
            active: false,
        });
        Ok(id)
    }

    /// Turn a reservation into an assignment if AM accepts the group.
    pub async fn activate(&self, reservation: Uuid) -> Result<(), AssignError> {
        let (tenant_id, group_id) = {
            let state = self.state.lock().unwrap();
            let reserved = state.assignments.iter().find(|a| a.id == reservation);
            let reserved = reserved.expect("the reservation exists");
            (reserved.tenant_id, reserved.group_id)
        };
        let eligible = Arc::clone(&self.eligible.lock().unwrap());
        let answer = eligible(tenant_id, group_id).await;
        let meanwhile = self.state.lock().unwrap().before_activation.pop_front();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        match answer {
            Ok(true) => {
                let mut state = self.state.lock().unwrap();
                let reserved = state.assignments.iter_mut().find(|a| a.id == reservation);
                reserved.expect("the reservation exists").active = true;
                state.decisions.push((group_id, Decision::Assigned));
                Ok(())
            }
            Ok(false) => {
                self.revoke(reservation);
                Err(AssignError::GroupNotEligible)
            }
            Err(reason) => Err(AssignError::NoAnswer(reason)),
        }
    }

    /// Assign `role` to the group and return the id of the assignment.
    pub async fn assign(
        &self,
        admin: Uuid,
        tenant_id: Uuid,
        group_id: Uuid,
        role: &str,
    ) -> Result<Uuid, AssignError> {
        let id = self.reserve(admin, tenant_id, group_id, role)?;
        self.activate(id).await?;
        Ok(id)
    }

    /// Remove an assignment or a reservation.
    pub fn revoke(&self, id: Uuid) {
        let mut state = self.state.lock().unwrap();
        state.assignments.retain(|a| a.id != id);
    }

    /// The roles that the members of the group have.
    pub fn roles_of(&self, tenant_id: Uuid, group_id: Uuid) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state.active_roles(tenant_id, group_id).cloned().collect()
    }

    /// How many questions of AM have arrived.
    pub fn questions(&self) -> usize {
        self.state.lock().unwrap().questions
    }

    /// The decisions about the group, in order.
    pub fn decisions(&self, group_id: Uuid) -> Vec<Decision> {
        let state = self.state.lock().unwrap();
        let of_group = state.decisions.iter().filter(|(id, _)| *id == group_id);
        of_group.map(|(_, decision)| *decision).collect()
    }

    /// Let this happen after the next decision about a new member that has none
    /// yet, before AM gets the answer.
    pub fn meanwhile(&self, happens: impl Future<Output = ()> + Send + 'static) {
        let mut state = self.state.lock().unwrap();
        state.meanwhile.push_back(Box::pin(happens));
    }

    /// Let this happen after the next answer about the assignments of a group
    /// that has none yet, before AM gets it.
    pub fn during_check(&self, happens: impl Future<Output = ()> + Send + 'static) {
        let mut state = self.state.lock().unwrap();
        state.during_check.push_back(Box::pin(happens));
    }

    /// Let this happen after the next answer of AM about a group that has none
    /// yet, before the authority acts on it.
    pub fn before_activation(&self, happens: impl Future<Output = ()> + Send + 'static) {
        let mut state = self.state.lock().unwrap();
        state.before_activation.push_back(Box::pin(happens));
    }

    /// Count a question and behave as told.
    async fn take_question(&self) -> Result<(), UserGroupGrantGuardError> {
        let behavior = {
            let mut state = self.state.lock().unwrap();
            state.questions += 1;
            state.behavior
        };
        match behavior {
            Behavior::Answer => Ok(()),
            Behavior::Fail => Err(UserGroupGrantGuardError::Unavailable {
                detail: "the test wants a failure".to_owned(),
            }),
            Behavior::Hang => std::future::pending().await,
        }
    }

    /// The instance that the gear of the authority publishes under `name`.
    pub fn instance(&self, name: &str) -> (GtsInstanceId, Value) {
        guard_instance(name, self.policy)
    }

    /// Bind the client of the instance `name`, as the gear does in `init`.
    pub fn bind(self: &Arc<Self>, hub: &ClientHub, name: &str) {
        let (id, _) = self.instance(name);
        let guard: Arc<dyn UserGroupGrantGuard> = Arc::<Self>::clone(self);
        hub.register_scoped::<dyn UserGroupGrantGuard>(ClientScope::gts_id(id.as_ref()), guard);
    }
}

impl State {
    fn active_roles(&self, tenant_id: Uuid, group_id: Uuid) -> impl Iterator<Item = &String> {
        self.assignments
            .iter()
            .filter(move |a| a.active && (a.tenant_id, a.group_id) == (tenant_id, group_id))
            .map(|a| &a.role)
    }
}

/// The document of a grant guard with this policy.
pub fn guard_instance(name: &str, policy: AssignmentPolicy) -> (GtsInstanceId, Value) {
    let id = UserGroupGrantGuardSpecV1::gts_make_instance_id(&format!("test.am._.{name}.v1"));
    let instance = PluginV1::<UserGroupGrantGuardSpecV1> {
        id: id.clone(),
        vendor: "test".to_owned(),
        priority: 0,
        properties: UserGroupGrantGuardSpecV1 {
            assignment_policy: policy,
        },
    };
    let document = serde_json::to_value(&instance).expect("JSON");
    (id, document)
}

#[async_trait]
impl UserGroupGrantGuard for TestGrantAuthority {
    async fn check_member_addition(
        &self,
        ctx: &SecurityContext,
        addition: &MemberAddition,
    ) -> Result<(), UserGroupGrantGuardError> {
        self.take_question().await?;
        let (decided, meanwhile) = {
            let mut state = self.state.lock().unwrap();
            let missing = state
                .active_roles(addition.tenant_id, addition.group_id)
                .find(|role| !state.rights.contains(&(ctx.subject_id(), (*role).clone())))
                .cloned();
            let decision = match missing {
                None => Decision::Admitted,
                Some(_) => Decision::Refused,
            };
            state.decisions.push((addition.group_id, decision));
            let decided = missing.map_or(Ok(()), |role| {
                Err(UserGroupGrantGuardError::Refused {
                    reason: ROLE_NOT_ASSIGNABLE.to_owned(),
                    detail: format!("the caller may not assign {role}"),
                })
            });
            (decided, state.meanwhile.pop_front())
        };
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        decided
    }

    async fn has_blocking_assignments(
        &self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<bool, UserGroupGrantGuardError> {
        self.take_question().await?;
        let (blocked, during_check) = {
            let mut state = self.state.lock().unwrap();
            let blocked = state
                .assignments
                .iter()
                .any(|a| (a.tenant_id, a.group_id) == (tenant_id, group_id));
            (blocked, state.during_check.pop_front())
        };
        if let Some(during_check) = during_check {
            during_check.await;
        }
        Ok(blocked)
    }
}

// ── Starts of AM ─────────────────────────────────────────────────────

/// Start a process of AM with this mode beside the authority, which asks the
/// reader of that process from then on. The error is the reason why it does not
/// start.
pub async fn start_beside(
    authority: &Arc<TestGrantAuthority>,
    db: &Arc<AmDbProvider>,
    mode: GrantMode,
) -> Result<Arc<PublishedGrantGuard>, String> {
    start_unless(&CancellationToken::new(), authority, db, mode).await
}

/// As [`start_beside`], for a start that can be cancelled.
pub async fn start_unless(
    cancelled: &CancellationToken,
    authority: &Arc<TestGrantAuthority>,
    db: &Arc<AmDbProvider>,
    mode: GrantMode,
) -> Result<Arc<PublishedGrantGuard>, String> {
    start_with(cancelled, authority, db, mode, Duration::from_secs(30)).await
}

/// As [`start_unless`], with this time limit for an answer of the authority.
pub async fn start_with(
    cancelled: &CancellationToken,
    authority: &Arc<TestGrantAuthority>,
    db: &Arc<AmDbProvider>,
    mode: GrantMode,
    guard_timeout: Duration,
) -> Result<Arc<PublishedGrantGuard>, String> {
    let hub = ClientHub::new();
    authority.bind(&hub, "guard");
    let published = vec![authority.instance("guard")];
    let grants = PublishedGrantGuard::new(mode, guard_timeout, published);
    let modes = GrantModeRepoImpl::new(Arc::clone(db));
    let started = grants.start(&hub, &modes, cancelled).await;
    started.map_err(|err| format!("{err:#}"))?;
    let grants = Arc::new(grants);
    authority.ask(reader(db, &grants, Duration::from_secs(30)));
    Ok(grants)
}

/// The reader that a process of AM with this grant authority registers.
pub fn reader(
    db: &Arc<AmDbProvider>,
    grants: &Arc<PublishedGrantGuard>,
    timeout: Duration,
) -> Arc<dyn PlatformUserGroupReadApi> {
    let memberships = Arc::new(MembershipReadRepoImpl::new(Arc::clone(db)));
    Arc::new(UserGroupReader::new(
        memberships,
        Arc::clone(grants) as _,
        timeout,
        Arc::new(NoopMetrics),
    ))
}

pub async fn stored_mode(db: &Arc<AmDbProvider>) -> Option<StoredGrantMode> {
    let modes = GrantModeRepoImpl::new(Arc::clone(db));
    let stored = modes.load().await.expect("load");
    stored.map(|stored| stored.mode)
}

/// Store this mode, whatever is stored now, as another process would.
pub async fn store_mode(db: &Arc<AmDbProvider>, mode: StoredGrantMode) {
    let modes = GrantModeRepoImpl::new(Arc::clone(db));
    let stored = modes.store_first(mode).await.expect("store");
    if stored.mode != mode {
        changed(&modes, stored, mode).await;
    }
}

/// On a database without a mode.
pub async fn assert_the_mode_changes_only_from_what_was_read(modes: &GrantModeRepoImpl) {
    use StoredGrantMode::{Closing, Disabled, Required};
    let nothing = GrantModeRecord {
        mode: Required,
        revision: 1,
    };
    assert_unchanged(modes, None, nothing).await;

    let first = modes.store_first(Required).await.expect("store");
    let second = modes.store_first(Disabled).await.expect("store");
    assert_eq!((first.mode, second), (Required, first), "the first stays");

    let closing = changed(modes, first, Closing).await;
    assert_unchanged(modes, Some(closing), first).await;
    let another_mode = GrantModeRecord {
        mode: Disabled,
        ..closing
    };
    assert_unchanged(modes, Some(closing), another_mode).await;

    // The mode goes away and comes back. What was read before is out of date.
    let required = changed(modes, closing, Required).await;
    let closing_again = changed(modes, required, Closing).await;
    assert_unchanged(modes, Some(closing_again), closing).await;
    changed(modes, closing_again, Disabled).await;
}

/// Change the mode from what was read, and find the change in the database.
async fn changed(
    modes: &GrantModeRepoImpl,
    from: GrantModeRecord,
    to: StoredGrantMode,
) -> GrantModeRecord {
    let changed = modes.change(from, to).await.expect("change");
    let changed = changed.expect("nobody else changes it");
    assert_eq!(changed.mode, to);
    assert_eq!(modes.load().await.expect("load"), Some(changed));
    changed
}

/// A change from `outdated` leaves what is stored.
async fn assert_unchanged(
    modes: &GrantModeRepoImpl,
    stored: Option<GrantModeRecord>,
    outdated: GrantModeRecord,
) {
    let changed = modes.change(outdated, StoredGrantMode::Disabled).await;
    assert_eq!(changed.expect("change"), None, "{outdated:?}");
    assert_eq!(modes.load().await.expect("load"), stored);
}

/// A database that has this group of the tenant and no mode, as after a
/// repeated migration. `disabled` must not be stored without a check.
pub async fn assert_a_group_without_a_mode_is_checked(
    db: &Arc<AmDbProvider>,
    tenant: Uuid,
    group: Uuid,
) {
    const ADMIN: Uuid = Uuid::from_u128(0xCAFE);
    assert_eq!(stored_mode(db).await, None);
    let authority = TestGrantAuthority::for_every_group();
    authority.allow(ADMIN, "owner");
    let assigned = authority.assign(ADMIN, tenant, group, "owner").await;
    let assignment = assigned.expect("assign");

    let refused = start_beside(&authority, db, GrantMode::Disabled).await;

    let refused = refused.err().expect("a role is left");
    assert!(refused.contains(&group.to_string()), "{refused}");
    assert_eq!(stored_mode(db).await, Some(StoredGrantMode::Required));

    authority.revoke(assignment);
    let started = start_beside(&authority, db, GrantMode::Disabled).await;
    started.map(drop).expect("start");
    assert_eq!(stored_mode(db).await, Some(StoredGrantMode::Disabled));
}

// ── Two processes that store a grant mode at the same moment ─────────

/// A store that two processes have both read before one of them writes.
struct BothReadFirst {
    modes: GrantModeRepoImpl,
    read: Arc<Barrier>,
    /// Only the first read waits for the other process.
    has_read: AtomicBool,
}

#[async_trait]
impl GrantModeRepo for BothReadFirst {
    async fn load(&self) -> Result<Option<GrantModeRecord>, DomainError> {
        let mode = self.modes.load().await;
        if !self.has_read.swap(true, Ordering::SeqCst) {
            self.read.wait().await;
        }
        mode
    }

    async fn store_first(&self, mode: StoredGrantMode) -> Result<GrantModeRecord, DomainError> {
        self.modes.store_first(mode).await
    }

    async fn change(
        &self,
        from: GrantModeRecord,
        to: StoredGrantMode,
    ) -> Result<Option<GrantModeRecord>, DomainError> {
        self.modes.change(from, to).await
    }

    async fn groups_after(&self, after: Option<Uuid>) -> Result<Vec<GroupRef>, DomainError> {
        self.modes.groups_after(after).await
    }
}

/// A guard that knows of no assignment.
struct NothingAssigned;

#[async_trait]
impl AssignmentCheck for NothingAssigned {
    async fn has_assignment(&self, _: Uuid, _: Uuid) -> Result<bool, DomainError> {
        Ok(false)
    }
}

/// Start two processes with these configured modes. Returns what each start
/// ended with.
async fn start_at_once(
    db: &Arc<AmDbProvider>,
    configured: [GrantMode; 2],
) -> [Result<(), GrantModeError>; 2] {
    let read = Arc::new(Barrier::new(2));
    let [one, two] = configured.map(|mode| {
        let modes = BothReadFirst {
            modes: GrantModeRepoImpl::new(Arc::clone(db)),
            read: Arc::clone(&read),
            has_read: AtomicBool::new(false),
        };
        tokio::spawn(async move {
            let never = CancellationToken::new();
            settle_mode(mode, &modes, Ok(&NothingAssigned), &never).await
        })
    });
    [one.await.expect("join"), two.await.expect("join")]
}

/// What two processes that start at the same moment find and want.
pub struct Race {
    pub stored: Option<StoredGrantMode>,
    /// Whether there is a group already.
    pub with_group: bool,
    pub configured: [GrantMode; 2],
}

/// Every race that ends with one mode and the processes that want it.
pub fn races() -> impl Iterator<Item = Race> {
    use GrantMode::{Disabled, Required};
    let race = |stored, with_group, configured| Race {
        stored,
        with_group,
        configured,
    };
    let closing = Some(StoredGrantMode::Closing);
    [
        race(None, false, [Required, Disabled]),
        race(None, false, [Required, Required]),
        race(None, true, [Required, Disabled]),
        race(None, true, [Disabled, Disabled]),
        race(Some(StoredGrantMode::Disabled), true, [Required, Required]),
        race(Some(StoredGrantMode::Required), true, [Disabled, Disabled]),
        race(closing, true, [Required, Disabled]),
        race(closing, true, [Required, Required]),
        race(closing, true, [Disabled, Disabled]),
    ]
    .into_iter()
}

/// Whatever two processes with these configured modes do at the same moment,
/// one mode is left, and exactly the processes that are configured with it
/// start. `stored` is the mode before.
pub async fn assert_one_mode_is_left(
    db: &Arc<AmDbProvider>,
    stored: Option<StoredGrantMode>,
    configured: [GrantMode; 2],
) {
    assert_eq!(stored_mode(db).await, stored);

    let results = start_at_once(db, configured).await;

    let left = stored_mode(db).await.expect("a stored mode");
    let race = format!("{stored:?}, {configured:?}: {results:?}");
    for (result, mode) in results.iter().zip(configured.map(StoredGrantMode::from)) {
        match result {
            Ok(()) => assert_eq!(mode, left, "{race}"),
            Err(GrantModeError::Overtaken) => assert_ne!(mode, left, "{race}"),
            Err(other) => panic!("{other}: {race}"),
        }
    }
    assert!(
        configured.contains(&GrantMode::Required) && left == StoredGrantMode::Required
            || configured.contains(&GrantMode::Disabled) && left == StoredGrantMode::Disabled,
        "{race}"
    );
}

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
//!    without an answer it stays a reservation.
//!
//! [`TestGrantAuthority::assign`] does both. A test that needs something to
//! happen in between calls them one by one.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use account_management::domain::error::DomainError;
use account_management::domain::user_group::grants::{
    AssignmentCheck, GrantMode, GrantModeError, GrantModeRepo, GroupRef, settle_mode,
};
use account_management::infra::storage::repo_impl::{AmDbProvider, GrantModeRepoImpl};
use account_management_sdk::{
    AssignmentPolicy, MemberAddition, UserGroupGrantGuard, UserGroupGrantGuardError,
    UserGroupGrantGuardSpecV1,
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Barrier;
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_security::SecurityContext;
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
}

pub struct TestGrantAuthority {
    policy: AssignmentPolicy,
    /// Whether AM lets a group get a role, by tenant and group.
    eligible: Box<dyn Fn(Uuid, Uuid) -> Eligibility + Send + Sync>,
    state: Mutex<State>,
}

impl TestGrantAuthority {
    /// `eligible` stands for the question to AM whether a group can get a role.
    pub fn new<F, A>(policy: AssignmentPolicy, eligible: F) -> Arc<Self>
    where
        F: Fn(Uuid, Uuid) -> A + Send + Sync + 'static,
        A: Future<Output = Result<bool, String>> + Send + 'static,
    {
        Arc::new(Self {
            policy,
            eligible: Box::new(move |tenant_id, group_id| Box::pin(eligible(tenant_id, group_id))),
            state: Mutex::default(),
        })
    }

    /// A sound authority for tests in which every group can get a role.
    pub fn for_every_group() -> Arc<Self> {
        Self::new(AssignmentPolicy::RosterIndependent, |_, _| async {
            Ok(true)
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
        match (self.eligible)(tenant_id, group_id).await {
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
        let state = self.state.lock().unwrap();
        Ok(state
            .assignments
            .iter()
            .any(|a| (a.tenant_id, a.group_id) == (tenant_id, group_id)))
    }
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
    async fn load(&self) -> Result<Option<GrantMode>, DomainError> {
        let mode = self.modes.load().await;
        if !self.has_read.swap(true, Ordering::SeqCst) {
            self.read.wait().await;
        }
        mode
    }

    async fn store_first(&self, mode: GrantMode) -> Result<GrantMode, DomainError> {
        self.modes.store_first(mode).await
    }

    async fn change(&self, from: GrantMode, to: GrantMode) -> Result<bool, DomainError> {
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
        tokio::spawn(async move { settle_mode(mode, &modes, Ok(&NothingAssigned)).await })
    });
    [one.await.expect("join"), two.await.expect("join")]
}

/// Whatever two processes with these configured modes do at the same moment,
/// one mode is left, and exactly the processes that are configured with it
/// start. `stored` is the mode before.
pub async fn assert_one_mode_is_left(
    db: &Arc<AmDbProvider>,
    stored: Option<GrantMode>,
    configured: [GrantMode; 2],
) {
    let modes = GrantModeRepoImpl::new(Arc::clone(db));
    assert_eq!(modes.load().await.expect("load"), stored);

    let results = start_at_once(db, configured).await;

    let left = modes.load().await.expect("load").expect("a stored mode");
    for (result, mode) in results.iter().zip(configured) {
        match result {
            Ok(()) => assert_eq!(mode, left, "{configured:?}: {results:?}"),
            Err(GrantModeError::Overtaken) => assert_ne!(mode, left, "{configured:?}: {results:?}"),
            Err(other) => panic!("{configured:?}: {other:?}"),
        }
    }
    assert!(configured.contains(&left));
}

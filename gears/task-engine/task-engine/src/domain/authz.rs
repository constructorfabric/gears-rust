//! Authorization of every entry point (PRD §5.11).
//!
//! Each call asks the policy decision point for **one action** on a task or
//! a queue and gets back an [`AccessScope`]. The scope is then applied to
//! every database statement of the call, so a policy limits rows even where
//! the code forgets to check.
//!
//! Rules that hold for every caller of this module:
//!
//! - **Fail closed.** A refusal is [`AuthzError::Denied`]; a decision point
//!   that cannot be reached is [`AuthzError::Unavailable`]; an answer the
//!   engine cannot turn into a scope is [`AuthzError::Failed`]. Nothing is
//!   changed in any of the three cases, and only the first one says that
//!   the caller has no access.
//! - **Never inside a transaction.** A decision is a network call; ask
//!   first, then open the transaction.
//! - **A task the caller may not read does not exist for the caller.** Reads
//!   apply the scope to the query and report "not found"; they never say
//!   "forbidden" about a task identifier.

use std::collections::HashMap;
use std::sync::Arc;

use authz_resolver_sdk::pep::{AccessRequest, PolicyEnforcer, ResourceType};
use authz_resolver_sdk::{AuthZResolverApi, BarrierMode, EnforcerError, TenantMode};
use task_engine_sdk::gts::{QUEUE_TYPE, TASK_TYPE};
use toolkit_macros::domain_model;
use toolkit_security::{
    AccessScope, ScopeConstraint, ScopeFilter, ScopeValue, SecurityContext, pep_properties,
};
use uuid::Uuid;

use crate::domain::authority::Verdict;

/// What a policy may limit tasks by (DESIGN §3.3 Authorization Model).
///
/// For **one task** the engine has read the task before it asks, so it
/// knows the value of each of these and decides a limit on any of them on
/// the task ([`settle`]). For **many tasks** (a search, a claim) a limit
/// goes into the statement that chooses the tasks: the live and the ended
/// rows of a task keep a column for each of these ([`ManyTasks`]).
const TASK_PROPERTIES: &[&str] = &[
    pep_properties::OWNER_TENANT_ID,
    pep_properties::RESOURCE_ID,
    PROP_OWNER_ID,
    PROP_TYPE_ID,
    PROP_QUEUE_ID,
    PROP_ASSIGNEE_SUBJECT,
    PROP_CREATED_BY,
];

/// Tasks as a protected resource, for a question about many tasks. A
/// question about one task names the concrete type of the task instead
/// ([`Authorizer::task`]).
pub const TASK: ResourceType = ResourceType::from_static(TASK_TYPE, TASK_PROPERTIES);

/// Queues as a protected resource. A queue itself is a registry object, but
/// what the engine keeps about it (holds, backlog counters) is kept per
/// tenant, so policies may limit queue actions by tenant, and by nothing
/// else: the scope goes into the task tables, where `id` is a task.
pub const QUEUE: ResourceType =
    ResourceType::from_static(QUEUE_TYPE, &[pep_properties::OWNER_TENANT_ID]);

/// Property with the task type. A request carries the GTS identifier of
/// the type; a constraint may name the type by that identifier or by its
/// registry reference.
pub const PROP_TYPE_ID: &str = "type_id";
/// Property with the queue; as [`PROP_TYPE_ID`].
pub const PROP_QUEUE_ID: &str = "queue_id";
/// Property with the subject that created the task.
pub const PROP_CREATED_BY: &str = "created_by";
/// Property with the owner subject of the task, when it has one.
pub const PROP_OWNER_ID: &str = pep_properties::OWNER_ID;
/// Property with the subject that holds the task, when one does.
pub const PROP_ASSIGNEE_SUBJECT: &str = "assignee_subject";
/// Resource property of a creator check: the resource the check asks
/// about, as the task input names it, when that name is no UUID. A UUID is
/// sent as the identifier of the resource instead.
pub const PROP_RESOURCE_ID: &str = "resource_id";

/// Most creator checks of one task that are asked at the same time.
const CREATOR_CHECKS_AT_ONCE: usize = 8;

/// An action on tasks. The names are the `action` of the engine's
/// permissions.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskAction {
    /// Create a task.
    Create,
    /// Read tasks, their history, entries and notes.
    Read,
    /// Claim tasks and work on them under a lease.
    Claim,
    /// Cancel a task.
    Cancel,
    /// Pause and resume a task.
    Pause,
    /// Retry a failed task.
    Retry,
    /// Rename a task and edit its notes.
    Update,
    /// Answer an input wait.
    Resolve,
    /// Change the urgency or priority of a task.
    Expedite,
    /// Look a task up on behalf of a resource gear.
    Lookup,
    /// Remove a task.
    Delete,
    /// Operator actions across tenants.
    Admin,
}

impl TaskAction {
    /// Every action.
    pub const ALL: [Self; 12] = [
        Self::Create,
        Self::Read,
        Self::Claim,
        Self::Cancel,
        Self::Pause,
        Self::Retry,
        Self::Update,
        Self::Resolve,
        Self::Expedite,
        Self::Lookup,
        Self::Delete,
        Self::Admin,
    ];

    /// The action name sent to the decision point.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Read => "read",
            Self::Claim => "claim",
            Self::Cancel => "cancel",
            Self::Pause => "pause",
            Self::Retry => "retry",
            Self::Update => "update",
            Self::Resolve => "resolve",
            Self::Expedite => "expedite",
            Self::Lookup => "lookup",
            Self::Delete => "delete",
            Self::Admin => "admin",
        }
    }
}

/// An action on queues.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueueAction {
    /// Read queues and their counters.
    Read,
    /// Hold and release a queue.
    Configure,
}

impl QueueAction {
    /// Every action.
    pub const ALL: [Self; 2] = [Self::Read, Self::Configure];

    /// The action name sent to the decision point.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Configure => "configure",
        }
    }
}

/// Why a call may not go on.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthzError {
    /// The decision point refused, or its policy does not cover the task
    /// the call is about. The caller gets `403`.
    #[error("access denied")]
    Denied,
    /// The decision point could not be reached. The caller gets `503` and may
    /// try again.
    #[error("the authorization service is not available")]
    Unavailable,
    /// The decision point answered, and the engine cannot use the answer:
    /// its constraints do not compile (a limit on a property the engine
    /// did not offer, a permit without the constraints that were asked
    /// for), or the outcome is of a kind this version does not know.
    ///
    /// It is a fault between the decision point and the engine, so it is
    /// **no refusal**: the caller gets `500`, and a worker keeps its lease.
    /// It is never a permission either.
    #[error("the answer of the authorization service cannot be used")]
    Failed,
}

impl From<EnforcerError> for AuthzError {
    fn from(error: EnforcerError) -> Self {
        match error {
            EnforcerError::AccessDenied(_) => Self::Denied,
            // The decision point was not reached, or did not answer in
            // time; the same question may be answered later.
            ref failed if failed.is_pdp_unavailable() => Self::Unavailable,
            // Any other failure of the evaluation, a compile failure, or
            // an outcome class this version does not know. None says "no
            // access", so none may take a task from its worker, and none
            // is worth a retry by the caller.
            unusable => {
                tracing::error!(
                    error = %unusable,
                    "an answer of the authorization service cannot be used"
                );
                Self::Failed
            }
        }
    }
}

/// What a decision about tasks is asked for.
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskTarget<'a> {
    /// The task, when the call is about one task.
    pub task_id: Option<Uuid>,
    /// Tenant the task belongs to, or will belong to.
    pub owner_tenant_id: Option<Uuid>,
    /// GTS identifier of the task type.
    pub task_type: Option<&'a str>,
    /// Registry reference of the task type.
    pub type_ref: Option<Uuid>,
    /// GTS identifier of the queue.
    pub queue: Option<&'a str>,
    /// Registry reference of the queue.
    pub queue_ref: Option<Uuid>,
    /// Subject that created the task.
    pub created_by: Option<Uuid>,
    /// Owner subject of the task, when it has one.
    pub owner_id: Option<Uuid>,
    /// Subject that holds the task, when one does.
    pub assignee_subject: Option<Uuid>,
}

/// A type or a queue, as a policy names it.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Named {
    /// A task type.
    TaskType,
    /// A queue.
    Queue,
}

/// The answer of the decision point about **many tasks**: a search or a
/// claim. It is no scope yet. A policy names a type or a queue by its GTS
/// identifier, and the rows keep registry references; the caller reads the
/// references of [`ManyTasks::names`] and gets the scopes from
/// [`ManyTasks::bound`].
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct ManyTasks {
    scope: AccessScope,
}

/// The scopes of a call about many tasks.
///
/// A policy may limit tasks by seven properties, and only the live and the
/// ended rows of a task have a column for each. So such a call has two
/// scopes, and each statement takes the one that fits its table:
///
/// - [`TaskScopes::tasks`] is the policy in full. It goes into the
///   statement that **chooses** tasks (the read of a search, the read and
///   the guarded update of a claim), which is always on those rows.
/// - [`TaskScopes::rows`] keeps the limits on the tenant only. It goes
///   into every other statement of the call (the immutable row, timers,
///   waits, history), and those name the tasks that were chosen. It says
///   less than the policy, so it must never choose a task.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct TaskScopes {
    tasks: AccessScope,
    rows: AccessScope,
}

impl TaskScopes {
    /// The scopes for a policy scope whose limits are all on columns of
    /// the task rows.
    #[must_use]
    pub fn new(tasks: AccessScope) -> Self {
        let rows = tenant_rows(&tasks);
        Self { tasks, rows }
    }

    /// The same scopes for a call that reads the tasks of **one queue**
    /// only, as each read of a claim does: a limit on the queue says
    /// nothing more there. An alternative whose limit does not name the
    /// queue is left out (it covers no task of the queue), and the limit
    /// is taken out of the others.
    ///
    /// A decision point that answers every question about a queue with a
    /// limit on that queue would otherwise give each queue of a claim a
    /// scope of its own, and the claim could not read them as one.
    #[must_use]
    pub fn in_queue(self, queue: Uuid) -> Self {
        if !self.tasks.has_property(PROP_QUEUE_ID) {
            return self;
        }
        let names_queue = |filter: &ScopeFilter| {
            filter
                .values()
                .iter()
                .any(|value| matches!(value, ScopeValue::Uuid(id) if *id == queue))
        };
        let mut kept = Vec::new();
        for constraint in self.tasks.constraints() {
            let (on_queue, other): (Vec<ScopeFilter>, Vec<ScopeFilter>) = constraint
                .filters()
                .iter()
                .cloned()
                .partition(|filter| filter.property() == PROP_QUEUE_ID);
            if !on_queue.iter().all(names_queue) {
                continue;
            }
            // An alternative with no other limit keeps its limit on the
            // queue: an alternative cannot be empty.
            kept.push(ScopeConstraint::try_new(other).unwrap_or_else(|_| constraint.clone()));
        }
        Self::new(AccessScope::from_constraints(kept))
    }

    /// The policy in full, for the statement that chooses tasks.
    #[must_use]
    pub fn tasks(&self) -> &AccessScope {
        &self.tasks
    }

    /// The tenants of the policy, for the other rows of chosen tasks.
    #[must_use]
    pub fn rows(&self) -> &AccessScope {
        &self.rows
    }
}

/// Whether a scope that [`settle`] left covers the target: one of its
/// alternatives has only limits on the tenant and on the task, and each
/// names the tenant or the task of the target.
fn covers(scope: &AccessScope, target: &TaskTarget<'_>) -> bool {
    if scope.is_unconstrained() {
        return true;
    }
    scope.constraints().iter().any(|constraint| {
        constraint.filters().iter().all(|filter| {
            let of_target = match filter.property() {
                pep_properties::OWNER_TENANT_ID => target.owner_tenant_id,
                pep_properties::RESOURCE_ID => target.task_id,
                _ => None,
            };
            of_target.is_some_and(|id| {
                filter
                    .values()
                    .iter()
                    .any(|value| matches!(value, ScopeValue::Uuid(named) if *named == id))
            })
        })
    })
}

/// The limits of a scope on the tenant alone; a scope without any limit
/// stays as it is.
///
/// It is the scope for the rows around an authorized task that have no
/// column for anything but the tenant, and for the per-tenant counters
/// (DESIGN §2.1): a call writes them after its task row was authorized
/// under the scope in full, and a write for a tenant the caller's scope
/// does not cover fails in the database layer.
#[must_use]
pub fn tenant_rows(scope: &AccessScope) -> AccessScope {
    if scope.is_unconstrained() {
        scope.clone()
    } else {
        scope.tenant_only()
    }
}

impl ManyTasks {
    /// The types and queues the answer names by a GTS identifier, each
    /// once.
    #[must_use]
    pub fn names(&self) -> Vec<(Named, String)> {
        let mut names = Vec::new();
        for filter in self
            .scope
            .constraints()
            .iter()
            .flat_map(ScopeConstraint::filters)
        {
            let kind = match filter.property() {
                PROP_TYPE_ID => Named::TaskType,
                PROP_QUEUE_ID => Named::Queue,
                _ => continue,
            };
            if !filter.is_representable_in_memory() {
                continue;
            }
            for value in filter.values() {
                if let ScopeValue::String(name) = value {
                    let name = (kind, name.clone());
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
        }
        names
    }

    /// The scopes of the call, with every name replaced by the registry
    /// reference the caller found for it.
    ///
    /// A scope is a list of alternatives; each is a list of limits that
    /// must all hold. Each alternative is made ready for the database, or
    /// left out, which can only give less:
    ///
    /// - a limit on the type or the queue keeps the references it names,
    ///   and gets the reference of each name; a name without a reference
    ///   (the registry does not know it, or it is a pattern) matches no
    ///   task;
    /// - a limit on the task, the creator, the owner or the holder keeps
    ///   its UUID values; any other value matches no task;
    /// - a limit with no value left, a limit of a kind the engine does not
    ///   apply to these properties (a group), and a limit on any other
    ///   property take their alternative out;
    /// - an alternative **without a limit on the tenant** is left out too:
    ///   the other rows of a task are found by the tenant alone
    ///   ([`TaskScopes::rows`]).
    ///
    /// No alternative left is an empty scope: the call finds no task.
    ///
    /// # Errors
    ///
    /// [`AuthzError::Failed`] when alternatives were left out for having
    /// no limit on the tenant, and nothing else is left: the engine cannot
    /// use such an answer, and it is no refusal.
    pub fn bound(
        self,
        references: &HashMap<(Named, String), Uuid>,
    ) -> Result<TaskScopes, AuthzError> {
        if self.scope.is_unconstrained() {
            return Ok(TaskScopes::new(self.scope));
        }
        let mut kept = Vec::new();
        let mut without_tenant = false;
        for constraint in self.scope.constraints() {
            let Some(filters) = constraint
                .filters()
                .iter()
                .map(|filter| in_columns(filter, references))
                .collect::<Option<Vec<ScopeFilter>>>()
            else {
                continue;
            };
            if !filters
                .iter()
                .any(|filter| filter.property() == pep_properties::OWNER_TENANT_ID)
            {
                without_tenant = true;
                continue;
            }
            kept.push(ScopeConstraint::new(filters));
        }
        if kept.is_empty() && without_tenant {
            tracing::error!(
                "a policy limits many tasks and names no tenant in any of its alternatives"
            );
            return Err(AuthzError::Failed);
        }
        Ok(TaskScopes::new(AccessScope::from_constraints(kept)))
    }
}

/// One limit of a policy on many tasks, as the columns of the task rows
/// can check it; `None` when it matches no task or cannot be applied.
fn in_columns(
    filter: &ScopeFilter,
    references: &HashMap<(Named, String), Uuid>,
) -> Option<ScopeFilter> {
    let named = match filter.property() {
        // Every table has the tenant, and the database applies each kind
        // of limit on it.
        pep_properties::OWNER_TENANT_ID => return Some(filter.clone()),
        pep_properties::RESOURCE_ID | PROP_OWNER_ID | PROP_CREATED_BY | PROP_ASSIGNEE_SUBJECT => {
            None
        }
        PROP_TYPE_ID => Some(Named::TaskType),
        PROP_QUEUE_ID => Some(Named::Queue),
        _ => return None,
    };
    if !filter.is_representable_in_memory() {
        return None;
    }
    let found: Vec<Uuid> = filter
        .values()
        .iter()
        .filter_map(|value| match (value, named) {
            (ScopeValue::Uuid(id), _) => Some(*id),
            (ScopeValue::String(name), Some(named)) => {
                references.get(&(named, name.clone())).copied()
            }
            _ => None,
        })
        .collect();
    if found.is_empty() {
        return None;
    }
    Some(ScopeFilter::in_uuids(filter.property(), found))
}

/// Asks the decision point and returns scopes.
#[domain_model]
#[derive(Clone)]
pub struct Authorizer {
    enforcer: PolicyEnforcer,
    /// Says whether the client of the decision point is known; `None` when
    /// it was given at the start.
    wired: Option<Wired>,
}

/// Whether the client of the decision point is known yet.
type Wired = Arc<dyn Fn() -> bool + Send + Sync>;

impl Authorizer {
    /// An authorizer over the platform's decision point.
    #[must_use]
    pub fn new(authz: Arc<dyn AuthZResolverApi>) -> Self {
        Self::over(PolicyEnforcer::new(authz))
    }

    /// An authorizer over an enforcement point, which may look the client of
    /// the decision point up with every call: one that runs in another
    /// process is known only after the engine is built. Say with
    /// [`Authorizer::wired_when`] how the engine can tell.
    #[must_use]
    pub const fn over(enforcer: PolicyEnforcer) -> Self {
        Self {
            enforcer,
            wired: None,
        }
    }

    /// Tells the authorizer how to see that the client of the decision
    /// point is known. While `wired` says no, every decision is
    /// [`AuthzError::Unavailable`]: the enforcement point reports a missing
    /// client as an internal error, which would otherwise be read as an
    /// answer the engine cannot use.
    #[must_use]
    pub fn wired_when(mut self, wired: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.wired = Some(Arc::new(wired));
        self
    }

    /// What a failed question is to the caller.
    fn failed(&self, error: EnforcerError) -> AuthzError {
        let not_wired = self.wired.as_ref().is_some_and(|wired| !wired());
        if not_wired && !matches!(error, EnforcerError::AccessDenied(_)) {
            return AuthzError::Unavailable;
        }
        error.into()
    }

    /// Asks for one action on **one task**: a task that is to be created,
    /// or one the engine has read.
    ///
    /// The question names the concrete type of the task as the resource
    /// type and offers every property of [`TASK_PROPERTIES`]; the answer is
    /// then settled against the task ([`settle`]).
    ///
    /// A target without a tenant is a task the engine did not find. The
    /// question is then asked about no task, and the scope that comes back
    /// keeps the limits on the tenant only: the statements of the call will
    /// match nothing, and the scope must fit every table.
    ///
    /// # Errors
    ///
    /// [`AuthzError::Denied`] when the caller may not do it, or when the
    /// policy does not cover the task; [`AuthzError::Unavailable`] when no
    /// decision could be had; [`AuthzError::Failed`] for an answer the
    /// engine cannot use.
    pub async fn task(
        &self,
        ctx: &SecurityContext,
        action: TaskAction,
        target: TaskTarget<'_>,
    ) -> Result<AccessScope, AuthzError> {
        let mut request = AccessRequest::new();
        if let Some(tenant) = target.owner_tenant_id {
            request = request.resource_property(pep_properties::OWNER_TENANT_ID, tenant);
        }
        if let Some(task_type) = target.task_type {
            request = request.resource_property(PROP_TYPE_ID, task_type);
        }
        if let Some(queue) = target.queue {
            request = request.resource_property(PROP_QUEUE_ID, queue);
        }
        if let Some(created_by) = target.created_by {
            request = request.resource_property(PROP_CREATED_BY, created_by);
        }
        if let Some(owner_id) = target.owner_id {
            request = request.resource_property(PROP_OWNER_ID, owner_id);
        }
        if let Some(assignee) = target.assignee_subject {
            request = request.resource_property(PROP_ASSIGNEE_SUBJECT, assignee);
        }
        let Some(tenant) = target.owner_tenant_id else {
            // A task the engine has not found. A decision point that
            // walks the tenant tree refuses a request that names a
            // resource without its tenant, so no task is named.
            let scope = self
                .enforcer
                .access_scope_with(ctx, &TASK, action.as_str(), None, &request)
                .await
                .map_err(|error| self.failed(error))?;
            return Ok(tenant_rows(&scope));
        };
        let resource = one_task(target.task_type);
        let scope = self
            .enforcer
            .access_scope_with(ctx, &resource, action.as_str(), target.task_id, &request)
            .await
            .map_err(|error| self.failed(error))?;
        settle(scope, tenant, &target)
    }

    /// Asks for one action on a task when **no statement of the call is
    /// run under the answer**: the right to create that a manual retry
    /// needs, and the rights to expedite and to hold that a create needs
    /// besides the right to create.
    ///
    /// [`Authorizer::task`] leaves the limits on the tenant and on the task
    /// identifier to the database. Here no statement takes them, so they
    /// are decided on the target, as an insert under the answer would
    /// decide them: one alternative must hold in full. A limit that names
    /// no values (a subtree of tenants, a group) does not hold.
    ///
    /// # Errors
    ///
    /// As [`Authorizer::task`]; and [`AuthzError::Denied`] when no
    /// alternative of the answer covers the tenant of the target.
    pub async fn allowed(
        &self,
        ctx: &SecurityContext,
        action: TaskAction,
        target: TaskTarget<'_>,
    ) -> Result<(), AuthzError> {
        let scope = self.task(ctx, action, target).await?;
        if covers(&scope, &target) {
            Ok(())
        } else {
            tracing::debug!("a policy allowed the action, but not in the tenant of the task");
            Err(AuthzError::Denied)
        }
    }

    /// Asks for one action on **many tasks**: a search, or a claim from
    /// `queue`.
    ///
    /// The question names the base task type and no task, and offers every
    /// property of [`TASK_PROPERTIES`]. A policy that covers no task is an
    /// empty answer and no refusal: the search finds nothing, the claim
    /// takes nothing.
    ///
    /// # Errors
    ///
    /// See [`Authorizer::task`].
    pub async fn tasks(
        &self,
        ctx: &SecurityContext,
        action: TaskAction,
        queue: Option<&str>,
    ) -> Result<ManyTasks, AuthzError> {
        let mut request = AccessRequest::new().allow_empty_scope(true);
        if let Some(queue) = queue {
            request = request.resource_property(PROP_QUEUE_ID, queue);
        }
        let scope = self
            .enforcer
            .access_scope_with(ctx, &TASK, action.as_str(), None, &request)
            .await
            .map_err(|error| self.failed(error))?;
        Ok(ManyTasks { scope })
    }

    /// Asks every creator check of a task, several at a time
    /// ([`Authorizer::creator`]). The checks that are asked together are
    /// all answered, and the first of them, in the order of the task type,
    /// that is not proved ends the call: the same task gets the same
    /// answer every time.
    ///
    /// # Errors
    ///
    /// See [`Authorizer::creator`].
    pub async fn creators(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        asked: &[Verdict],
    ) -> Result<(), AuthzError> {
        for together in asked.chunks(CREATOR_CHECKS_AT_ONCE) {
            let answers = futures_util::future::join_all(
                together
                    .iter()
                    .map(|verdict| self.creator(ctx, tenant_id, verdict)),
            )
            .await;
            answers.into_iter().collect::<Result<(), AuthzError>>()?;
        }
        Ok(())
    }

    /// Asks whether the caller may do what a task will do for it: one
    /// creator check of a task type (PRD §5.11 Creator authority).
    ///
    /// The resource belongs to another gear, so the engine cannot apply the
    /// returned constraints to a query. It accepts only an answer it can
    /// evaluate completely itself, on the two facts it sent: the tenant of
    /// the task and the identifier of the resource (ADR-0016). An answer
    /// with any other constraint is one only the owning gear could
    /// evaluate, and is a refusal.
    ///
    /// The question is a decision and no query, so it does not ask for
    /// constraints: a plain "yes" of the decision point is a proof. It is
    /// asked for the tenant of the task alone (`root_only`), with barriers
    /// respected (DESIGN §3.3 Creator authority).
    ///
    /// # Errors
    ///
    /// See [`Authorizer::task`]. [`AuthzError::Denied`] also for an answer
    /// the engine cannot evaluate.
    pub async fn creator(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        verdict: &Verdict,
    ) -> Result<(), AuthzError> {
        let resource = ResourceType::new(
            verdict.resource_type.clone(),
            &[pep_properties::OWNER_TENANT_ID, pep_properties::RESOURCE_ID],
        );
        let mut request = AccessRequest::new()
            .context_tenant_id(tenant_id)
            .tenant_mode(TenantMode::RootOnly)
            .barrier_mode(BarrierMode::Respect)
            .require_constraints(false)
            .resource_property(pep_properties::OWNER_TENANT_ID, tenant_id);
        // A resource named by a UUID is asked about by its identifier; any
        // other name goes along as a property.
        let resource_id = Uuid::parse_str(&verdict.resource_id).ok();
        if resource_id.is_none() {
            request = request.resource_property(PROP_RESOURCE_ID, verdict.resource_id.as_str());
        }
        let answer = self
            .enforcer
            .access_scope_with(ctx, &resource, &verdict.action, resource_id, &request)
            .await;
        let scope = match answer {
            Ok(scope) => scope,
            // Constraints on what only the owning gear knows of the
            // resource (its owner, its folder). Here that is an answer
            // with a meaning: the engine cannot prove the right, and the
            // create is refused. Nothing is stored and no lease is at
            // stake, unlike in a worker call.
            Err(EnforcerError::CompileFailed(unproved)) => {
                tracing::debug!(
                    error = %unproved,
                    resource_type = %verdict.resource_type,
                    "a creator check was allowed with constraints only the owning gear can evaluate"
                );
                return Err(AuthzError::Denied);
            }
            Err(other) => return Err(self.failed(other)),
        };
        if !proves(&scope, tenant_id, resource_id) {
            tracing::debug!(
                resource_type = %verdict.resource_type,
                action = %verdict.action,
                "a creator check was allowed with constraints the engine cannot evaluate"
            );
            return Err(AuthzError::Denied);
        }
        Ok(())
    }

    /// Asks for one action on queues; `queue` is the GTS identifier of the
    /// queue when the call is about one queue.
    ///
    /// A queue is an object of the platform, and what the engine keeps for
    /// it (backlog counters, tasks) is kept per tenant. So the answer is
    /// always a scope of tenants, and the queue goes along as the property
    /// [`PROP_QUEUE_ID`], as it does for a claim. The queue is never named
    /// as the resource of the request: the engine has no tenant to send
    /// with it, and a decision point that walks the tenant tree refuses a
    /// request that names a resource without its tenant.
    ///
    /// # Errors
    ///
    /// See [`Authorizer::task`].
    pub async fn queue(
        &self,
        ctx: &SecurityContext,
        action: QueueAction,
        queue: Option<&str>,
    ) -> Result<AccessScope, AuthzError> {
        let mut request = AccessRequest::new().allow_empty_scope(queue.is_none());
        if let Some(queue) = queue {
            request = request.resource_property(PROP_QUEUE_ID, queue);
        }
        self.enforcer
            .access_scope_with(ctx, &QUEUE, action.as_str(), None, &request)
            .await
            .map_err(|error| self.failed(error))
    }

    /// Asks for one action on one queue when **no statement of the call
    /// is run under the answer**: a hold or a release, which change the
    /// row of the queue and no row of a tenant.
    ///
    /// The answer is decided here, as [`Authorizer::allowed`] decides one
    /// about a task: one alternative must hold in full for the tenant the
    /// caller acts in. An answer about a queue has limits on the tenant
    /// only ([`QUEUE`]).
    ///
    /// # Errors
    ///
    /// As [`Authorizer::queue`]; and [`AuthzError::Denied`] when no
    /// alternative of the answer covers `tenant`.
    pub async fn queue_allowed(
        &self,
        ctx: &SecurityContext,
        action: QueueAction,
        queue: &str,
        tenant: Uuid,
    ) -> Result<(), AuthzError> {
        let scope = self.queue(ctx, action, Some(queue)).await?;
        let target = TaskTarget {
            task_id: None,
            owner_tenant_id: Some(tenant),
            task_type: None,
            type_ref: None,
            queue: None,
            queue_ref: None,
            created_by: None,
            owner_id: None,
            assignee_subject: None,
        };
        if covers(&scope, &target) {
            Ok(())
        } else {
            tracing::debug!(
                "a policy allowed the action on queues, but not in the caller's tenant"
            );
            Err(AuthzError::Denied)
        }
    }
}

/// One task as a protected resource: its concrete type, so that a policy
/// can be written for one task type, a pattern of types, or all of them (a
/// permission on the base type covers every type derived from it). A type
/// the registry could not name is asked about as the base type.
fn one_task(task_type: Option<&str>) -> ResourceType {
    match task_type {
        Some(name) if name.starts_with(TASK_TYPE) => {
            ResourceType::new(name.to_owned(), TASK_PROPERTIES)
        }
        _ => TASK,
    }
}

/// Whether the database checks a limit on this property in the statements
/// of a call about one task; any other limit is decided on the task the
/// engine read.
///
/// The tenant is on every table. The task identifier is not (the history
/// and the tenant counters have none), so a limit on it is decided here
/// when the task is known; every statement of the call names the task
/// anyway.
fn in_the_rows(property: &str, target: &TaskTarget<'_>) -> bool {
    property == pep_properties::OWNER_TENANT_ID
        || (property == pep_properties::RESOURCE_ID && target.task_id.is_none())
}

/// Settles the answer about one task against what the engine knows of the
/// task, and returns the scope for the statements of the call.
///
/// A scope is a list of alternatives; each is a list of limits that must
/// all hold. A limit on the tenant or on the task identifier stays in the
/// scope and is checked by the database in every statement. A limit on any
/// other property of [`TASK_PROPERTIES`] (creator, owner, type, queue, assignee)
/// cannot be: the tables of entries, notes, waits and timers have no such
/// column. The engine decides such a limit here, on the task it read:
///
/// - an alternative with a limit that does not hold is dropped;
/// - an alternative whose limits of this kind all hold keeps its other
///   limits and is **tied to the tenant of this task**. Without that, an
///   alternative that named the creator and no tenant would be left with
///   no limit at all.
///
/// What is left says less than the policy did: "the tasks this subject
/// created" has become "this tenant". That is sound for the call it is
/// made for, and only for that call: the engine decided the rest on this
/// task, and every statement of a call about one task names that task
/// itself. The scope must not be kept for another task.
///
/// No alternative left means the policy does not cover the task: a
/// refusal. An answer without such limits is returned as it came.
///
/// A limit the engine **cannot decide** (a type named by its identifier
/// when the registry gave the engine no name for the type of the task) is
/// neither "holds" nor "does not hold". Its alternative is left out, which
/// can only give less; and when no other alternative covers the task, the
/// answer is one the engine cannot use ([`AuthzError::Failed`]), not a
/// refusal.
fn settle(
    scope: AccessScope,
    tenant: Uuid,
    target: &TaskTarget<'_>,
) -> Result<AccessScope, AuthzError> {
    let decided_here = |filter: &ScopeFilter| !in_the_rows(filter.property(), target);
    if !scope
        .constraints()
        .iter()
        .any(|constraint| constraint.filters().iter().any(decided_here))
    {
        return Ok(scope);
    }
    let mut kept = Vec::new();
    let mut undecided = false;
    for constraint in scope.constraints() {
        let (here, mut in_rows): (Vec<ScopeFilter>, Vec<ScopeFilter>) = constraint
            .filters()
            .iter()
            .cloned()
            .partition(|filter| decided_here(filter));
        if here.is_empty() {
            kept.push(constraint.clone());
            continue;
        }
        let held: Vec<Option<bool>> = here
            .iter()
            .map(|filter| known_to_hold(filter, target))
            .collect();
        if held.contains(&Some(false)) {
            continue;
        }
        if held.contains(&None) {
            undecided = true;
            continue;
        }
        in_rows.push(ScopeFilter::eq(pep_properties::OWNER_TENANT_ID, tenant));
        kept.push(ScopeConstraint::new(in_rows));
    }
    if kept.is_empty() && undecided {
        tracing::error!(
            "a policy limits the action by the name of a type or a queue, \
             and the registry gave no name for that of the task"
        );
        return Err(AuthzError::Failed);
    }
    if kept.is_empty() {
        tracing::debug!("a policy allowed the action, and none of its limits covers the task");
        return Err(AuthzError::Denied);
    }
    Ok(AccessScope::from_constraints(kept))
}

/// Whether a limit on a property of the task holds for the task the
/// engine read; `None` when the engine cannot tell.
///
/// A limit it would have to look up (a group, a subtree) and a property it
/// did not offer are "no": the decision point may not use them. A type or
/// a queue that a limit names by its identifier, while the registry gave
/// the engine no name for that of the task, is "cannot tell".
fn known_to_hold(filter: &ScopeFilter, target: &TaskTarget<'_>) -> Option<bool> {
    if !filter.is_representable_in_memory() {
        return Some(false);
    }
    if filter.property() == pep_properties::RESOURCE_ID {
        return Some(
            filter
                .values()
                .iter()
                .any(|value| matches!(value, ScopeValue::Uuid(id) if target.task_id == Some(*id))),
        );
    }
    // A type and a queue have two names: the GTS identifier the request
    // carried, and the registry reference the rows keep.
    let (reference, name) = match filter.property() {
        PROP_OWNER_ID => (target.owner_id, None),
        PROP_CREATED_BY => (target.created_by, None),
        PROP_ASSIGNEE_SUBJECT => (target.assignee_subject, None),
        PROP_TYPE_ID => (target.type_ref, target.task_type),
        PROP_QUEUE_ID => (target.queue_ref, target.queue),
        _ => return Some(false),
    };
    // The name of a type or queue the registry did not give is shown by
    // its reference ([`crate::domain::service`], `names`), and tells
    // nothing about a limit by name.
    let unnamed = name.is_some_and(|name| Uuid::parse_str(name).is_ok());
    let mut cannot_tell = false;
    let holds = filter.values().iter().any(|value| match value {
        ScopeValue::Uuid(id) => reference == Some(*id),
        ScopeValue::String(text) => {
            cannot_tell |= unnamed;
            name == Some(text.as_str())
        }
        _ => false,
    });
    if !holds && cannot_tell {
        return None;
    }
    Some(holds)
}

/// Whether a permit holds for a resource of which the engine knows only the
/// tenant and, when it is a UUID, the identifier.
///
/// A scope is a list of alternatives; one of them must hold in full. A
/// filter on any other property, a filter on the identifier of a resource
/// that has none the engine can compare, and a membership the engine would
/// have to look up are all unknown, and unknown is "no".
fn proves(scope: &AccessScope, tenant_id: Uuid, resource_id: Option<Uuid>) -> bool {
    if scope.is_unconstrained() {
        return true;
    }
    scope.constraints().iter().any(|constraint| {
        constraint
            .filters()
            .iter()
            .all(|filter| holds(filter, tenant_id, resource_id))
    })
}

fn holds(filter: &ScopeFilter, tenant_id: Uuid, resource_id: Option<Uuid>) -> bool {
    let known = match filter.property() {
        pep_properties::OWNER_TENANT_ID => Some(tenant_id),
        pep_properties::RESOURCE_ID => resource_id,
        _ => None,
    };
    let Some(known) = known else {
        return false;
    };
    match filter {
        // A tenant is in its own subtree; any other root needs the tenant
        // tree, which the engine does not read.
        ScopeFilter::InTenantSubtree(subtree) => {
            filter.property() == pep_properties::OWNER_TENANT_ID
                && subtree.root_tenant_id().as_uuid() == Some(tenant_id)
        }
        _ if filter.is_representable_in_memory() => filter
            .values()
            .iter()
            .any(|value| value.as_uuid() == Some(known)),
        _ => false,
    }
}

/// The scope of the engine's own background work.
///
/// Timers, lease scans, retention and reconciliation act for no caller and
/// touch rows of every tenant. This function is the **only** place that
/// makes an unrestricted scope; each use names why it has no caller, so the
/// uses can be listed and reviewed (PRD §5.11).
#[must_use]
pub fn engine_scope(reason: EngineScopeReason) -> AccessScope {
    tracing::trace!(reason = reason.as_str(), "engine scope");
    AccessScope::allow_all()
}

/// The scope for a statement on a table that has **no tenant column**:
/// the queue-wide concurrency slots, the holds of queues and the worker
/// sessions (DESIGN §2.1, the first item of the complete list).
///
/// A limit on tenants cannot be applied to such a table, and the database
/// layer then denies every row of it. So the storage layer names this scope
/// for exactly these statements, and takes the scope of its caller for
/// every table that has a tenant: a request path gives the tenants of its
/// caller there ([`tenant_rows`]), and a wrong tenant in the key of a
/// counter is stopped by the database layer.
///
/// What keeps a caller to its own rows in these tables is the guard of each
/// statement: the key of a queue the call was authorized for, the subject
/// of the worker, or the session named by a task row that was read under
/// the scope of the caller.
///
/// The engine's own work and the heartbeat reach the same tables under
/// [`engine_scope`], which is the same scope with a reason to it.
#[must_use]
pub fn untenanted_scope() -> AccessScope {
    AccessScope::allow_all()
}

/// Why a piece of background work reads or writes without a caller's scope.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineScopeReason {
    /// Firing durable timers.
    Timers,
    /// Requeueing the tasks of expired worker sessions and missed deadlines.
    LeaseScan,
    /// Removing data whose retention has ended.
    Retention,
    /// Recomputing counters from task rows.
    Reconciliation,
    /// Renewing a worker session and reading the state of its leases. The
    /// session, not a policy decision, proves the caller.
    Heartbeat,
    /// Reading a lease the caller's scope no longer covers, and giving the
    /// task back to the queue.
    Revocation,
    /// Dispatch across tenants inside a claim that was already authorized.
    Dispatch,
    /// Counting the queued tasks of a queue or of the engine, for the
    /// sampled depth ceilings. Only the count leaves the query.
    DepthSample,
    /// Reading one task by its identifier before the decision about it,
    /// to tell the decision point whose task it is and what kind. The row
    /// is never returned and never written: the answer of the call comes
    /// from a read or a write under the caller's scope (DESIGN §3.3,
    /// prefetch).
    Prefetch,
}

impl EngineScopeReason {
    /// Lower-case name for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timers => "timers",
            Self::LeaseScan => "lease_scan",
            Self::Retention => "retention",
            Self::Reconciliation => "reconciliation",
            Self::Heartbeat => "heartbeat",
            Self::Revocation => "revocation",
            Self::Dispatch => "dispatch",
            Self::DepthSample => "depth_sample",
            Self::Prefetch => "prefetch",
        }
    }
}

#[cfg(test)]
#[path = "authz_tests.rs"]
mod authz_tests;

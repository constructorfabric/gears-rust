//! A user group is deleted: through the service, the sweep and the store, with
//! the Identity Resolver and a grant authority beside it. The scenarios run on
//! `SQLite` and on Postgres.
//!
//! Whatever happens during the check of a deletion runs in
//! [`TestGrantAuthority::during_check`]: after the authority has made up its
//! mind and before AM hears of it. So no scenario depends on the speed of the
//! machine.
//!
//! [`TestGrantAuthority::during_check`]: super::grant_authority::TestGrantAuthority::during_check

#![allow(
    clippy::cognitive_complexity,
    reason = "every assertion of a scenario counts, and a scenario is one story"
)]

use std::sync::Arc;
use std::time::Duration;

use account_management::domain::error::{DomainError, UserGroupConflictReason};
use account_management::domain::ports::metrics::NoopMetrics;
use account_management::domain::user::pending_deprovision::SETTLE_AFTER;
use account_management::domain::user_group::audit::{AuditActor, AuditLine};
use account_management::domain::user_group::deletion::model::DeletionOutcome::{
    self, Blocked, Deleted,
};
use account_management::domain::user_group::deletion::model::{
    Attempt, Begun, DeletionRequest, DeletionResult, GroupDeletion, GroupDeletionBacklog,
    IDLE_AFTER,
};
use account_management::domain::user_group::deletion::repo::GroupDeletionRepo;
use account_management::domain::user_group::deletion::service::UserGroupDeletionService;
use account_management::domain::user_group::deletion::sweep::UserGroupDeletionSweep;
use account_management::domain::user_group::grants::GrantMode::{Disabled, Required};
use account_management::domain::user_group::grants::StoredGrantMode;
use account_management::domain::user_group::model::UserGroupState;
use account_management::domain::user_group::replay::{StoredAnswer, Written};
use account_management::infra::storage::entity::{user_group_operations, user_groups};
use account_management::infra::storage::repo_impl::GroupDeletionRepoImpl;
use account_management::infra::user_group::guard::PublishedGrantGuard;
use account_management_sdk::UserGroupWriteOptions;
use authz_resolver_sdk::PolicyEnforcer;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use time::OffsetDateTime;
use tokio::sync::Barrier;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit_db::secure::{SecureDeleteExt, SecureEntityExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::driver_log::logged;
use super::grant_authority::{AssignError, Behavior, start_with};
use super::groups::{Granted, committed_events, one_group, whole_tenant};
use super::membership::{
    ADMIN, Members, OWNER, OWNER_ADMIN, Settings, assert_conflict, assert_fresh,
};
use super::{ACTIVE, Harness, SUSPENDED, allow_all, ctx_for_with_subject, mock_enforcer};

type Answer = Result<Written<DeletionResult>, DomainError>;

fn deletion_service(
    harness: &Harness,
    grants: Arc<PublishedGrantGuard>,
    enforcer: PolicyEnforcer,
) -> Arc<UserGroupDeletionService> {
    let (provider, outbox) = (Arc::clone(&harness.provider), Arc::clone(&harness.outbox));
    Arc::new(UserGroupDeletionService::new(
        Arc::clone(&harness.repo) as _,
        Arc::new(GroupDeletionRepoImpl::new(provider, outbox)),
        grants,
        enforcer,
    ))
}

/// The service of a process that has not accepted a grant mode, for tests about
/// something else.
pub fn service_without_grants(harness: &Harness) -> Arc<UserGroupDeletionService> {
    let grants = PublishedGrantGuard::new(Disabled, Duration::from_secs(30), Vec::new());
    deletion_service(harness, Arc::new(grants), mock_enforcer())
}

async fn operations(harness: &Harness) -> Vec<user_group_operations::Model> {
    let conn = harness.provider.conn().expect("conn");
    user_group_operations::Entity::find()
        .secure()
        .scope_with(&allow_all())
        .all(&conn)
        .await
        .expect("read the operations")
}

/// The request of [`ADMIN`] to delete the group with this version.
fn request(tenant_id: Uuid, group_id: Uuid, expected_version: i64) -> DeletionRequest {
    DeletionRequest {
        tenant_id,
        group_id,
        expected_version,
        actor: AuditActor::from(&ctx_for_with_subject(tenant_id, ADMIN)),
        correlation_id: Some("req-42".to_owned()),
        replay: None,
    }
}

/// Start the deletion of the group, as a request does before it asks the
/// authority. The group is `deleting` from now on and has the next version.
pub async fn begin_deletion(
    harness: &Harness,
    tenant: Uuid,
    group: Uuid,
    version: i64,
) -> GroupDeletion {
    let (provider, outbox) = (Arc::clone(&harness.provider), Arc::clone(&harness.outbox));
    let deletions = GroupDeletionRepoImpl::new(provider, outbox);
    let scope = AccessScope::for_tenant(tenant);
    let request = request(tenant, group, version);
    let begun = deletions.begin(&scope, &request).await;
    match begun.expect("begin") {
        Begun::Started(deletion) => deletion,
        other => panic!("there is one already: {other:?}"),
    }
}

/// Let every deletion that is not over be as if it had begun and moved this much
/// earlier.
pub async fn age_group_deletions(harness: &Harness, by: Duration) {
    use user_group_operations::{Column, Entity};
    let conn = harness.provider.conn().expect("conn");
    for row in operations(harness).await {
        if row.outcome.is_some() || row.replay_key.is_some() {
            continue;
        }
        Entity::update_many()
            .col_expr(Column::CreatedAt, Expr::value(row.created_at - by))
            .col_expr(Column::UpdatedAt, Expr::value(row.updated_at - by))
            .filter(Column::OperationId.eq(row.operation_id))
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("change the times");
    }
}

impl Members {
    pub fn group_deletion_service(
        &self,
        enforcer: PolicyEnforcer,
    ) -> Arc<UserGroupDeletionService> {
        deletion_service(&self.harness, Arc::clone(&self.grants), enforcer)
    }

    pub fn group_deletions(&self) -> GroupDeletionRepoImpl {
        let (provider, outbox) = (&self.harness.provider, &self.harness.outbox);
        GroupDeletionRepoImpl::new(Arc::clone(provider), Arc::clone(outbox))
    }

    pub fn group_deletion_sweep(&self) -> UserGroupDeletionSweep {
        UserGroupDeletionSweep::new(
            self.group_deletion_service(mock_enforcer()),
            Arc::new(self.group_deletions()),
            Arc::new(NoopMetrics),
        )
    }

    /// The same process with this time limit for an answer of the authority.
    async fn with_guard_timeout(&self, limit: Duration) -> Self {
        let (authority, provider) = (&self.authority, &self.harness.provider);
        let never = CancellationToken::new();
        let started = start_with(&never, authority, provider, self.settings.mode, limit).await;
        Self {
            grants: started.expect("start"),
            ..self.clone()
        }
        .seen_through(mock_enforcer())
    }

    /// The request of an administrator.
    async fn delete_with(&self, group: Uuid, version: i64, key: Option<&str>) -> Answer {
        let ctx = ctx_for_with_subject(self.tenant, ADMIN);
        let options = UserGroupWriteOptions::default();
        let options = match key {
            Some(key) => options.with_idempotency_key(key),
            None => options,
        };
        self.group_deletion_service(mock_enforcer())
            .delete(&ctx, self.tenant, group, version, options)
            .await
    }

    /// Delete the group as it is now.
    pub async fn delete_group(&self, group: Uuid) -> Answer {
        let version = self.stored_group(group).await.version;
        self.delete_with(group, version, None).await
    }

    /// Start a deletion that the authority says nothing about.
    pub async fn leave_deletion_unfinished(&self, group: Uuid) -> GroupDeletion {
        self.authority.behave(Behavior::Fail);
        let operation = pending(self.delete_group(group).await);
        self.authority.behave(Behavior::Answer);
        self.deletion_of_group(operation).await
    }

    /// The deletion that an administrator reads.
    async fn deletion_of_group(&self, operation: Uuid) -> GroupDeletion {
        let ctx = ctx_for_with_subject(self.tenant, ADMIN);
        let service = self.group_deletion_service(mock_enforcer());
        let read = service.get(&ctx, self.tenant, operation).await;
        read.expect("the deletion")
    }

    /// The outcome that an administrator reads.
    async fn outcome(&self, operation: Uuid) -> Option<DeletionOutcome> {
        self.deletion_of_group(operation).await.outcome
    }

    /// See [`age_group_deletions`].
    pub async fn age_group_deletions(&self, by: Duration) {
        age_group_deletions(&self.harness, by).await;
    }

    /// One pass after the deletions have stood still long enough.
    pub async fn sweep_groups_later(&self) {
        self.age_group_deletions(IDLE_AFTER).await;
        self.sweep().await;
    }

    /// Deletions and stored answers.
    pub async fn operations(&self) -> Vec<user_group_operations::Model> {
        operations(&self.harness).await
    }

    /// The answers to requests with a key. The row names the deletion too.
    async fn stored_answers(&self) -> Vec<DeletionResult> {
        let rows = self.operations().await.into_iter();
        rows.filter(|row| row.replay_key.is_some())
            .map(|row| {
                let answer = row.response.expect("an answer");
                let answer: StoredAnswer = serde_json::from_value(answer).expect("an answer");
                let result = answer.into_deletion().expect("an answer about a deletion");
                assert_eq!(row.monitor_id, Some(result.operation_id()));
                result
            })
            .collect()
    }

    pub async fn group_exists(&self, group: Uuid) -> bool {
        let conn = self.harness.provider.conn().expect("conn");
        let found = user_groups::Entity::find()
            .filter(user_groups::Column::Id.eq(group))
            .secure()
            .scope_with(&allow_all())
            .one(&conn)
            .await;
        found.expect("read the group").is_some()
    }

    /// State and version.
    async fn state_of(&self, group: Uuid) -> (Option<UserGroupState>, i64) {
        let group = self.stored_group(group).await;
        (UserGroupState::from_smallint(group.state), group.version)
    }

    /// The events about deletions of groups.
    async fn deletion_events(&self) -> Vec<AuditLine> {
        let (provider, outbox) = (&self.harness.provider, &self.harness.outbox);
        let events = committed_events(provider, outbox, self.tenant).await;
        let events = events.into_iter();
        events
            .filter(|event| event.operation == "user_group_delete")
            .collect()
    }

    /// Outcome, reason, group and actor of the events about deletions.
    async fn ended(&self) -> Vec<(String, Option<String>, Uuid, Uuid)> {
        let events = self.deletion_events().await.into_iter();
        events
            .map(|event| {
                (
                    event.outcome,
                    event.reason,
                    event.group_id.expect("a group"),
                    event.actor.expect("somebody asked for it").subject_id,
                )
            })
            .collect()
    }

    fn request(&self, group: Uuid, expected_version: i64) -> DeletionRequest {
        request(self.tenant, group, expected_version)
    }

    /// Store a deletion without a request that goes on with it.
    pub async fn begin_deletion(&self, group: Uuid) -> GroupDeletion {
        let version = self.stored_group(group).await.version;
        begin_deletion(&self.harness, self.tenant, group, version).await
    }

    async fn end(&self, deletion: &GroupDeletion, outcome: DeletionOutcome) -> Attempt {
        let deletions = self.group_deletions();
        let ended = deletions.end(deletion, outcome, Required, None).await;
        ended.expect("end")
    }

    async fn unfinished_groups(&self, limit: u64) -> Vec<Uuid> {
        let rows = self.group_deletions().unfinished(IDLE_AFTER, limit).await;
        let rows = rows.expect("read").into_iter();
        rows.map(|deletion| deletion.group_id).collect()
    }
}

/// The operation id of a deletion that is not over.
#[track_caller]
fn pending(answer: Answer) -> Uuid {
    match answer {
        Ok(Written::Fresh(DeletionResult::Unfinished { operation_id })) => operation_id,
        other => panic!("expected an unfinished deletion, got {other:?}"),
    }
}

/// The operation id of a deletion that is over.
#[track_caller]
fn deleted(answer: Answer) -> Uuid {
    match answer {
        Ok(Written::Fresh(DeletionResult::Deleted { operation_id })) => operation_id,
        other => panic!("expected a deletion, got {other:?}"),
    }
}

#[track_caller]
fn assert_blocked(answer: Answer) {
    match answer {
        Err(DomainError::UserGroupConflict {
            reason: UserGroupConflictReason::HasAssignments,
            detail,
        }) => {
            assert!(!detail.contains(OWNER), "it names the role: {detail}");
        }
        other => panic!("expected a blocked deletion, got {other:?}"),
    }
}

#[track_caller]
fn assert_stale(answer: Answer) {
    assert!(
        matches!(answer, Err(DomainError::UserGroupPreconditionFailed { .. })),
        "{answer:?}"
    );
}

/// The stored answer.
#[track_caller]
fn replayed(answer: Answer) -> DeletionResult {
    match answer {
        Ok(Written::Replayed(result)) => result,
        other => panic!("expected a stored answer, got {other:?}"),
    }
}

const fn unfinished(operation_id: Uuid) -> DeletionResult {
    DeletionResult::Unfinished { operation_id }
}

const DELETING: Option<UserGroupState> = Some(UserGroupState::Deleting);
const ACTIVE_GROUP: Option<UserGroupState> = Some(UserGroupState::Active);

/// The event of a blocked deletion.
fn denied(group: Uuid) -> (String, Option<String>, Uuid, Uuid) {
    let reason = "USER_GROUP_HAS_ASSIGNMENTS".to_owned();
    ("denied".to_owned(), Some(reason), group, ADMIN)
}

/// The event of a deletion.
fn gone(group: Uuid) -> (String, Option<String>, Uuid, Uuid) {
    ("ok".to_owned(), None, group, ADMIN)
}

/// One test per scenario. `$setup` is a function that returns the harness of a
/// new database and whatever must live as long as the database.
macro_rules! group_deletion_scenarios {
    ($setup:path) => {
        group_deletion_scenarios! { $setup =>
            a_group_goes_with_its_links_and_the_users_remain
            a_group_takes_its_removals_along
            a_group_with_a_role_stays_and_has_a_new_version
            members_keep_their_role_until_the_check_is_over
            a_check_that_answers_later_decides
            a_deletion_that_nobody_waits_for_ends_in_the_sweep
            a_second_request_finds_the_running_deletion
            a_reservation_from_before_the_check_blocks_the_deletion
            a_reservation_from_after_the_check_becomes_no_assignment
            an_addition_in_progress_does_not_outlive_a_deletion
            a_late_answer_changes_nothing_in_an_active_group
            a_late_answer_changes_nothing_in_a_new_deletion
            a_process_in_another_mode_decides_nothing
            a_deletion_whose_group_is_gone_is_an_internal_error
            without_grants_the_authority_is_not_asked_about_a_deletion
            a_group_deletion_ends_in_a_tenant_that_was_suspended_on_the_way
            a_repeated_deletion_gets_the_answer_of_the_first
            a_deletion_that_was_answered_as_unfinished_stays_so
            a_repeated_deletion_is_answered_only_to_who_may_delete_the_group
            the_answer_is_right_although_the_sweep_was_faster
            only_who_may_delete_the_group_reads_the_outcome
            an_outcome_is_kept_for_24_hours
            the_event_names_who_asked_and_in_which_request
            two_sweeps_at_once_end_a_deletion_once
            unfinished_deletions_come_in_the_order_of_their_last_move
            the_backlog_counts_what_is_not_over
            neither_kind_of_deletion_holds_up_the_other
        }
    };
    ($setup:path => $($scenario:ident)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $scenario() {
                let (harness, _database) = $setup().await;
                crate::common::group_deletion::$scenario(harness).await;
            }
        )+
    };
}

// ── The request ──────────────────────────────────────────────────────

pub async fn a_group_goes_with_its_links_and_the_users_remain(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, other) = (m.group().await, m.group().await);
    let users = [m.user(), m.user()];
    for user in users {
        assert_fresh(m.add(group, user).await);
    }
    assert_fresh(m.add(other, users[0]).await);

    let operation = deleted(m.delete_group(group).await);

    assert!(!m.group_exists(group).await);
    assert!(m.of(group).await.is_empty());
    assert_eq!(m.of(other).await, [users[0]]);
    assert_fresh(m.add(other, users[1]).await);
    assert_eq!(m.outcome(operation).await, Some(Deleted));
    assert_eq!(m.ended().await, [gone(group)], "one event for all of it");
    let again = m.delete_with(group, 1, None).await;
    assert!(
        matches!(again, Err(DomainError::UserGroupNotFound { .. })),
        "{again:?}"
    );
}

/// Nobody deletes the rows on purpose. They hold up no deletion, those from
/// before its beginning and those from after it.
pub async fn a_group_takes_its_removals_along(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, other, user) = (m.group().await, m.group().await, m.user());
    for group in [group, other] {
        assert_fresh(m.remove(group, user).await);
    }
    let removing = m.clone();
    m.authority.during_check(async move {
        assert_fresh(removing.remove(group, Uuid::new_v4()).await);
    });

    deleted(m.delete_group(group).await);

    let left = m.removals().await;
    let left: Vec<_> = left.iter().map(|row| row.group_id).collect();
    assert_eq!(left, [other]);
}

pub async fn a_group_with_a_role_stays_and_has_a_new_version(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, member) = (m.group().await, m.user());
    assert_fresh(m.add(group, member).await);
    let assigned = m.authority.assign(OWNER_ADMIN, m.tenant, group, OWNER);
    let assignment = assigned.await.expect("assign");

    assert_blocked(m.delete_with(group, 1, None).await);

    assert_eq!(m.state_of(group).await, (ACTIVE_GROUP, 3));
    assert_eq!(m.of(group).await, [member]);
    let user = m.user();
    let as_owner = m.add_as(OWNER_ADMIN, group, user, "k").await;
    assert_fresh(as_owner);
    assert_eq!(m.ended().await, [denied(group)]);

    m.authority.revoke(assignment);
    assert_stale(m.delete_with(group, 1, None).await);
    deleted(m.delete_with(group, 3, None).await);
}

/// The group holds the Owner role, the authority did not answer in time, and the
/// process was started again.
struct Unchecked {
    m: Members,
    group: Uuid,
    members: [Uuid; 2],
    assignment: Uuid,
    operation: Uuid,
}

impl Unchecked {
    async fn new(harness: Harness) -> Self {
        let m = Members::new(harness).await;
        let group = m.group().await;
        let members = [m.user(), m.user()];
        for user in members {
            assert_fresh(m.add(group, user).await);
        }
        let assigned = m.authority.assign(OWNER_ADMIN, m.tenant, group, OWNER);
        let assignment = assigned.await.expect("assign");
        m.authority.behave(Behavior::Hang);
        let m = m.with_guard_timeout(Duration::from_millis(100)).await;

        let operation = pending(m.delete_group(group).await);

        m.authority.behave(Behavior::Answer);
        Self {
            m: m.restarted(Required).await,
            group,
            members,
            assignment,
            operation,
        }
    }

    /// The groups that count for the user when authorization decides.
    async fn groups_of(&self, user: Uuid) -> Vec<Uuid> {
        let resolver = self.m.resolver().await;
        let groups = super::resolver::groups_of(&*resolver, self.m.tenant, user).await;
        groups.expect("the groups")
    }
}

pub async fn members_keep_their_role_until_the_check_is_over(harness: Harness) {
    let u = Unchecked::new(harness).await;
    let (m, group, [kept, removed]) = (&u.m, u.group, u.members);

    assert_eq!(m.state_of(group).await, (DELETING, 2));
    assert_eq!(m.outcome(u.operation).await, None);
    assert_eq!(m.authority.roles_of(m.tenant, group), [OWNER]);
    assert_eq!(u.groups_of(kept).await, [group]);

    let added = m.add_as(OWNER_ADMIN, group, m.user(), "k").await;
    assert_conflict(added, "GROUP_DELETING");
    let assigned = m.authority.assign(OWNER_ADMIN, m.tenant, group, OWNER);
    assert_eq!(assigned.await, Err(AssignError::GroupNotEligible));
    assert_fresh(m.remove(group, removed).await);
    assert!(u.groups_of(removed).await.is_empty());
}

pub async fn a_check_that_answers_later_decides(harness: Harness) {
    let u = Unchecked::new(harness).await;
    let (m, group, [member, _]) = (&u.m, u.group, u.members);
    m.sweep().await;
    assert_eq!(m.state_of(group).await, (DELETING, 2), "too early");

    m.sweep_groups_later().await;
    assert_eq!(m.outcome(u.operation).await, Some(Blocked));
    assert_eq!(m.state_of(group).await, (ACTIVE_GROUP, 3));
    assert_eq!(u.groups_of(member).await, [group]);

    m.authority.revoke(u.assignment);
    deleted(m.delete_group(group).await);
    assert!(u.groups_of(member).await.is_empty());
    assert_fresh(m.add(m.group().await, member).await);
    assert_eq!(m.ended().await, [denied(group), gone(group)]);
}

pub async fn a_deletion_that_nobody_waits_for_ends_in_the_sweep(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let deletion = m.leave_deletion_unfinished(group).await;

    // The authority is still down in the first pass.
    m.authority.behave(Behavior::Fail);
    m.sweep_groups_later().await;
    assert_eq!(m.outcome(deletion.operation_id).await, None);
    assert_eq!(m.of(group).await, [user]);

    m.authority.behave(Behavior::Answer);
    m.sweep_groups_later().await;
    assert_eq!(m.outcome(deletion.operation_id).await, Some(Deleted));
    assert!(!m.group_exists(group).await);
    assert!(m.of(group).await.is_empty());
    assert_eq!(m.ended().await, [gone(group)]);
}

pub async fn a_second_request_finds_the_running_deletion(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    let other = m.clone();
    m.authority.during_check(async move {
        assert_stale(other.delete_with(group, 1, None).await);
        let questions = other.authority.questions();

        let running = pending(other.delete_with(group, 2, None).await);
        let keyed = pending(other.delete_with(group, 2, Some("k")).await);

        assert_eq!(running, keyed);
        assert_eq!(other.authority.questions(), questions, "nobody is asked");
        assert_eq!(other.state_of(group).await, (DELETING, 2));
        let answers = other.stored_answers().await;
        assert_eq!(answers, [unfinished(running)]);
    });

    let operation = deleted(m.delete_with(group, 1, None).await);

    let repeated = m.delete_with(group, 2, Some("k")).await;
    assert_eq!(replayed(repeated), unfinished(operation));
    assert_eq!(m.ended().await, [gone(group)]);
}

// ── Roles and members at the same moment ─────────────────────────────

pub async fn a_reservation_from_before_the_check_blocks_the_deletion(harness: Harness) {
    let m = Members::new(harness).await;
    let (before, during) = (m.group().await, m.group().await);

    let reserved = m.authority.reserve(OWNER_ADMIN, m.tenant, before, OWNER);
    assert_blocked(m.delete_group(before).await);
    let activated = m.authority.activate(reserved.expect("reserve")).await;
    assert_eq!(activated, Ok(()), "the group is active again");
    assert_eq!(m.authority.roles_of(m.tenant, before), [OWNER]);

    // This one asks AM while the group is being deleted.
    let reserved = m.authority.reserve(OWNER_ADMIN, m.tenant, during, OWNER);
    let (authority, reserved) = (Arc::clone(&m.authority), reserved.expect("reserve"));
    m.authority.during_check(async move {
        let activated = authority.activate(reserved).await;
        assert_eq!(activated, Err(AssignError::GroupNotEligible));
    });
    assert_blocked(m.delete_group(during).await);
    assert!(m.authority.roles_of(m.tenant, during).is_empty());
    deleted(m.delete_group(during).await);
}

pub async fn a_reservation_from_after_the_check_becomes_no_assignment(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    let (authority, tenant) = (Arc::clone(&m.authority), m.tenant);
    let reserved = Arc::new(std::sync::Mutex::new(None));
    let late = Arc::clone(&reserved);
    m.authority.during_check(async move {
        let assigned = authority.assign(OWNER_ADMIN, tenant, group, OWNER).await;
        assert_eq!(assigned, Err(AssignError::GroupNotEligible));
        let reserved = authority.reserve(OWNER_ADMIN, tenant, group, OWNER);
        *late.lock().unwrap() = Some(reserved.expect("reserve"));
    });

    deleted(m.delete_group(group).await);

    // This one asks AM when the group is gone.
    let reserved = reserved.lock().unwrap().take().expect("it was reserved");
    let activated = m.authority.activate(reserved).await;
    assert_eq!(activated, Err(AssignError::GroupNotEligible));
    assert!(m.authority.roles_of(tenant, group).is_empty());
}

/// The whole deletion happens between the checks of an addition and its commit.
pub async fn an_addition_in_progress_does_not_outlive_a_deletion(harness: Harness) {
    let m = Members::new(harness).await;
    let (blocked, unfinished, free) = (m.group().await, m.group().await, m.group().await);
    let reserved = m.authority.reserve(OWNER_ADMIN, m.tenant, blocked, OWNER);
    reserved.expect("reserve");
    let user = m.user();

    let elsewhere = m.clone();
    m.authority.meanwhile(async move {
        assert_blocked(elsewhere.delete_group(blocked).await);
    });
    assert_conflict(m.add(blocked, user).await, "GROUP_CHANGED");

    let elsewhere = m.clone();
    m.authority.meanwhile(async move {
        elsewhere.leave_deletion_unfinished(unfinished).await;
    });
    assert_conflict(m.add(unfinished, user).await, "GROUP_DELETING");

    let elsewhere = m.clone();
    m.authority.meanwhile(async move {
        deleted(elsewhere.delete_group(free).await);
    });
    let added = m.add(free, user).await;
    assert!(
        matches!(added, Err(DomainError::UserGroupNotFound { .. })),
        "{added:?}"
    );
    for group in [blocked, unfinished, free] {
        assert!(m.of(group).await.is_empty());
    }
}

// ── Two workers ──────────────────────────────────────────────────────

/// The authority has told the request that the group is free. Before AM acts on
/// it, the group gets a reservation and the sweep finds it blocked.
async fn overtake(m: &Members, group: Uuid) {
    let reserved = m.authority.reserve(OWNER_ADMIN, m.tenant, group, OWNER);
    let reserved = reserved.expect("reserve");
    m.sweep_groups_later().await;
    assert_eq!(m.state_of(group).await, (ACTIVE_GROUP, 3));
    m.authority.revoke(reserved);
}

pub async fn a_late_answer_changes_nothing_in_an_active_group(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let elsewhere = m.clone();
    m.authority.during_check(async move {
        overtake(&elsewhere, group).await;
    });

    assert_blocked(m.delete_with(group, 1, None).await);

    assert_eq!(m.state_of(group).await, (ACTIVE_GROUP, 3));
    assert_eq!(m.of(group).await, [user]);
    assert_eq!(m.ended().await, [denied(group)]);
}

pub async fn a_late_answer_changes_nothing_in_a_new_deletion(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let elsewhere = m.clone();
    m.authority.during_check(async move {
        overtake(&elsewhere, group).await;
        elsewhere.leave_deletion_unfinished(group).await;
    });

    assert_blocked(m.delete_with(group, 1, None).await);

    assert_eq!(m.state_of(group).await, (DELETING, 4), "the new one runs");
    assert_eq!(m.of(group).await, [user]);
    m.sweep_groups_later().await;
    assert!(!m.group_exists(group).await);
    assert_eq!(m.ended().await, [denied(group), gone(group)]);
}

/// A process that runs without grants asks nobody, and would delete a group that
/// has got a role through another process.
pub async fn a_process_in_another_mode_decides_nothing(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let without_grants = m.restarted(Disabled).await;
    m.store_mode(StoredGrantMode::Required).await;
    m.authority.ask(m.resolver().await);
    let assigned = m.authority.assign(OWNER_ADMIN, m.tenant, group, OWNER);
    assigned.await.expect("assign");

    let operation = pending(without_grants.delete_group(group).await);
    without_grants.sweep_groups_later().await;
    assert_eq!(m.outcome(operation).await, None);

    // Not even the one that asks, while grants are being switched off.
    for stored in [StoredGrantMode::Closing, StoredGrantMode::Disabled] {
        m.store_mode(stored).await;
        m.sweep_groups_later().await;
        assert_eq!(m.outcome(operation).await, None, "{stored:?}");
    }
    m.delete_mode().await;
    m.sweep_groups_later().await;
    assert_eq!(m.outcome(operation).await, None, "no mode");
    assert_eq!(m.state_of(group).await, (DELETING, 2));
    assert_eq!(m.of(group).await, [user]);

    m.store_mode(StoredGrantMode::Required).await;
    m.sweep_groups_later().await;
    assert_eq!(m.outcome(operation).await, Some(Blocked));
    assert_eq!(m.of(group).await, [user]);
}

/// Only a deletion that is over removes its group. So the stored data contradict
/// each other here, and no later attempt can do better.
pub async fn a_deletion_whose_group_is_gone_is_an_internal_error(harness: Harness) {
    let m = Members::new(harness).await;
    for outcome in [Deleted, Blocked] {
        let deletion = m.begin_deletion(m.group().await).await;
        let conn = m.harness.provider.conn().expect("conn");
        user_groups::Entity::delete_many()
            .filter(user_groups::Column::Id.eq(deletion.group_id))
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("delete the group past AM");

        let deletions = m.group_deletions();
        let ended = deletions.end(&deletion, outcome, Required, None).await;

        let err = ended.expect_err("there is no group");
        assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
    }
}

/// Neither does it matter whether the deployment uses the groups any more.
pub async fn without_grants_the_authority_is_not_asked_about_a_deletion(harness: Harness) {
    let settings = Settings {
        mode: Disabled,
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    m.authority.behave(Behavior::Fail);

    deleted(m.switched_off().delete_group(group).await);

    assert!(!m.group_exists(group).await);
    assert_eq!(m.authority.questions(), 0);
}

pub async fn a_group_deletion_ends_in_a_tenant_that_was_suspended_on_the_way(harness: Harness) {
    let m = Members::new(harness).await;
    for in_the_sweep in [false, true] {
        let group = m.group().await;
        if in_the_sweep {
            m.leave_deletion_unfinished(group).await;
            m.set_status(m.tenant, SUSPENDED).await;
            m.sweep_groups_later().await;
        } else {
            let elsewhere = m.clone();
            m.authority.during_check(async move {
                elsewhere.set_status(elsewhere.tenant, SUSPENDED).await;
            });
            deleted(m.delete_group(group).await);
        }
        assert!(!m.group_exists(group).await, "{in_the_sweep}");
        m.set_status(m.tenant, ACTIVE).await;
    }

    let group = m.group().await;
    m.set_status(m.tenant, SUSPENDED).await;
    let refused = m.delete_group(group).await;
    assert!(
        matches!(refused, Err(DomainError::TenantNotActive { .. })),
        "{refused:?}"
    );
    let begun = m.group_deletions();
    let scope = AccessScope::for_tenant(m.tenant);
    let begun = begun.begin(&scope, &m.request(group, 1)).await;
    assert!(
        matches!(begun, Err(DomainError::TenantNotActive { .. })),
        "{begun:?}"
    );
    assert_eq!(m.state_of(group).await, (ACTIVE_GROUP, 1));
}

// ── Replay ───────────────────────────────────────────────────────────

/// The answer is stored before the check, so a repetition during it, or after a
/// crash, gets the address of the deletion. Then it becomes the real one.
pub async fn a_repeated_deletion_gets_the_answer_of_the_first(harness: Harness) {
    let m = Members::new(harness).await;
    let (free, blocked) = (m.group().await, m.group().await);
    let reserved = m.authority.reserve(OWNER_ADMIN, m.tenant, blocked, OWNER);
    let reserved = reserved.expect("reserve");
    let repeat_during_the_check = |group: Uuid| {
        let elsewhere = m.clone();
        m.authority.during_check(async move {
            let repeated = elsewhere.delete_with(group, 1, Some("k")).await;
            let DeletionResult::Unfinished { operation_id } = replayed(repeated) else {
                panic!("the check is not over");
            };
            assert_eq!(elsewhere.outcome(operation_id).await, None);
        });
    };

    repeat_during_the_check(free);
    let operation_id = deleted(m.delete_with(free, 1, Some("k")).await);
    let gone_now = DeletionResult::Deleted { operation_id };
    let repeated = m.delete_with(free, 1, Some("k")).await;
    assert_eq!(replayed(repeated), gone_now);
    let another = m.delete_with(free, 2, Some("k")).await;
    let Err(DomainError::UserGroupConflict { reason, .. }) = &another else {
        panic!("the key belongs to another request: {another:?}");
    };
    assert_eq!(reason.as_wire(), "IDEMPOTENCY_KEY_REUSED");

    repeat_during_the_check(blocked);
    assert_blocked(m.delete_with(blocked, 1, Some("k")).await);
    let answers = m.stored_answers().await;
    assert_eq!(answers, [gone_now]);
    m.authority.revoke(reserved);
    // Errors are not stored, so this is a new request.
    assert_stale(m.delete_with(blocked, 1, Some("k")).await);
    deleted(m.delete_with(blocked, 3, Some("k")).await);
}

/// The client reads the outcome of the deletion that it was told.
pub async fn a_deletion_that_was_answered_as_unfinished_stays_so(harness: Harness) {
    let m = Members::new(harness).await;
    for outcome in [Deleted, Blocked] {
        let group = m.group().await;
        m.authority.behave(Behavior::Fail);
        let operation = pending(m.delete_with(group, 1, Some("k")).await);
        m.authority.behave(Behavior::Answer);
        if outcome == Blocked {
            let reserved = m.authority.reserve(OWNER_ADMIN, m.tenant, group, OWNER);
            reserved.expect("reserve");
        }

        m.sweep_groups_later().await;

        let repeated = m.delete_with(group, 1, Some("k")).await;
        assert_eq!(replayed(repeated), unfinished(operation));
        assert_eq!(m.outcome(operation).await, Some(outcome));
    }
}

/// The stored answer is about a group, so it needs the right to that group, also when
/// the group is gone. Without it the answer is the one of a hidden group, and nothing
/// is done a second time.
pub async fn a_repeated_deletion_is_answered_only_to_who_may_delete_the_group(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, other) = (m.group().await, m.group().await);
    let delete = async |granted: Uuid, key: &str| {
        let enforcer = Granted::enforcer(vec![one_group(m.tenant, granted)]);
        let service = m.group_deletion_service(enforcer);
        let ctx = ctx_for_with_subject(m.tenant, ADMIN);
        let options = UserGroupWriteOptions::default().with_idempotency_key(key);
        service.delete(&ctx, m.tenant, group, 1, options).await
    };
    let operation_id = deleted(delete(group, "k").await);
    let questions = m.authority.questions();

    let repeated = delete(group, "k").await;
    let hidden = delete(other, "k").await;
    let new = delete(other, "new").await;

    assert_eq!(replayed(repeated), DeletionResult::Deleted { operation_id });
    for refused in [hidden, new] {
        let Err(DomainError::UserGroupNotFound { detail, resource }) = refused else {
            panic!("expected no group, got {refused:?}");
        };
        assert_eq!(detail, format!("user group {group} not found"));
        assert_eq!(resource, group.to_string());
    }
    assert_eq!(m.authority.questions(), questions);
    assert_eq!(m.ended().await, [gone(group)]);
}

/// The sweep has ended the deletion a moment before its request. The request
/// answers with the same outcome, and that is what a repetition must get.
pub async fn the_answer_is_right_although_the_sweep_was_faster(harness: Harness) {
    let m = Members::new(harness).await;
    let (free, blocked) = (m.group().await, m.group().await);

    let elsewhere = m.clone();
    m.authority.during_check(async move {
        elsewhere.sweep_groups_later().await;
        assert!(!elsewhere.group_exists(free).await);
    });
    let operation_id = deleted(m.delete_with(free, 1, Some("k")).await);
    let gone_now = DeletionResult::Deleted { operation_id };
    let repeated = m.delete_with(free, 1, Some("k")).await;
    assert_eq!(replayed(repeated), gone_now);

    let elsewhere = m.clone();
    m.authority.during_check(async move {
        overtake(&elsewhere, blocked).await;
    });
    assert_blocked(m.delete_with(blocked, 1, Some("k")).await);
    let answers = m.stored_answers().await;
    assert_eq!(answers, [gone_now]);
    assert_eq!(m.ended().await, [gone(free), denied(blocked)]);
}

// ── The outcome ──────────────────────────────────────────────────────

pub async fn only_who_may_delete_the_group_reads_the_outcome(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, other) = (m.group().await, m.group().await);
    let deletion = m.leave_deletion_unfinished(group).await;
    let read = async |rights, tenant: Uuid, operation: Uuid| {
        let service = m.group_deletion_service(Granted::enforcer(rights));
        let ctx = ctx_for_with_subject(m.tenant, ADMIN);
        service.get(&ctx, tenant, operation).await
    };
    let operation = deletion.operation_id;
    let (of_group, of_other) = (one_group(m.tenant, group), one_group(m.tenant, other));
    let everywhere = || vec![whole_tenant(m.tenant), whole_tenant(m.child)];

    for outcome in [None, Some(Deleted)] {
        if outcome.is_some() {
            m.sweep_groups_later().await;
            assert!(!m.group_exists(group).await);
        }
        for rights in [everywhere(), vec![of_group.clone()]] {
            let found = read(rights, m.tenant, operation).await;
            let expected = GroupDeletion {
                outcome,
                ..deletion.clone()
            };
            assert_eq!(found.expect("the deletion"), expected);
        }
        let hidden = read(vec![of_other.clone()], m.tenant, operation).await;
        let foreign = read(everywhere(), m.child, operation).await;
        let unknown = Uuid::new_v4();
        let unknown = (unknown, read(everywhere(), m.tenant, unknown).await);
        for (id, refused) in [(operation, hidden), (operation, foreign), unknown] {
            let Err(DomainError::UserGroupNotFound { detail, resource }) = refused else {
                panic!("expected no deletion, got {refused:?}");
            };
            assert_eq!(detail, format!("user group deletion {id} not found"));
            assert_eq!(resource, id.to_string());
        }
    }

    // A stored answer has an id too.
    deleted(m.delete_with(other, 1, Some("k")).await);
    let operations = m.operations().await;
    let answer = operations.iter().find(|row| row.replay_key.is_some());
    let answer = answer.expect("an answer").operation_id;
    let refused = read(everywhere(), m.tenant, answer).await;
    assert!(
        matches!(refused, Err(DomainError::UserGroupNotFound { .. })),
        "{refused:?}"
    );
}

/// The time counts from the end of the deletion, and not from its beginning.
pub async fn an_outcome_is_kept_for_24_hours(harness: Harness) {
    use user_group_operations::{Column, Entity};
    let m = Members::new(harness).await;
    let (old, unfinished) = (m.group().await, m.group().await);
    let deletion = m.leave_deletion_unfinished(old).await;
    m.age_group_deletions(Duration::from_secs(3 * 24 * 60 * 60))
        .await;
    m.sweep().await;
    m.leave_deletion_unfinished(unfinished).await;
    m.age_group_deletions(Duration::from_secs(3 * 24 * 60 * 60))
        .await;

    let expires_at = async || {
        let operations = m.operations().await;
        let is_old = |row: &&user_group_operations::Model| row.group_id == old;
        let row = operations.iter().find(is_old).expect("the old one");
        row.expires_at.expect("it is over")
    };
    // The expiry is a time of the database, whose clock can be a little ahead.
    let left = expires_at().await - OffsetDateTime::now_utc();
    let from_24_hours = (left - time::Duration::hours(24)).abs();
    assert!(from_24_hours < time::Duration::minutes(1), "{left}");
    let deletions = m.group_deletions();
    let scope = AccessScope::for_tenant(m.tenant);
    let find = async || {
        let found = deletions
            .find(&scope, m.tenant, deletion.operation_id)
            .await;
        found.expect("read")
    };
    assert!(find().await.is_some());

    let expire = Entity::update_many()
        .col_expr(Column::ExpiresAt, Expr::value(OffsetDateTime::now_utc()))
        .filter(Column::OperationId.eq(deletion.operation_id))
        .secure()
        .scope_with(&allow_all());
    let expired = expire.exec(&m.harness.provider.conn().expect("conn")).await;
    expired.expect("expire");

    assert_eq!(find().await, None, "before the row is removed");
    let groups = super::groups::service(&m.harness, mock_enforcer());
    let removed = groups
        .delete_expired_operations(&CancellationToken::new())
        .await
        .expect("remove");
    assert_eq!(removed, 1);
    let left = m.operations().await;
    let left: Vec<_> = left.iter().map(|row| row.group_id).collect();
    assert_eq!(left, [unfinished], "unfinished work never expires");
}

pub async fn the_event_names_who_asked_and_in_which_request(harness: Harness) {
    let m = Members::new(harness).await;
    for blocked in [false, true] {
        let group = m.group().await;
        if blocked {
            let reserved = m.authority.reserve(OWNER_ADMIN, m.tenant, group, OWNER);
            reserved.expect("reserve");
        }
        m.begin_deletion(group).await;

        m.sweep_groups_later().await;
    }

    let events = m.deletion_events().await;
    let outcomes: Vec<_> = events.iter().map(|event| event.outcome.as_str()).collect();
    assert_eq!(outcomes, ["ok", "denied"]);
    for event in events {
        let actor = event.actor.expect("somebody asked for it");
        assert_eq!(actor.subject_id, ADMIN);
        assert_eq!(actor.subject_tenant_id, m.tenant);
        assert_eq!(event.correlation_id.as_deref(), Some("req-42"));
    }
}

// ── The sweep ────────────────────────────────────────────────────────

/// A replica that has lost its lease does not know it at once.
pub async fn two_sweeps_at_once_end_a_deletion_once(harness: Harness) {
    let m = Members::new(harness).await;
    let mut expected = Vec::new();
    for blocked in [false, true] {
        let group = m.group().await;
        if blocked {
            let reserved = m.authority.reserve(OWNER_ADMIN, m.tenant, group, OWNER);
            reserved.expect("reserve");
        }
        let deletion = m.begin_deletion(group).await;
        m.age_group_deletions(IDLE_AFTER).await;
        // Both have the deletion and wait for the authority.
        let both_wait = Arc::new(Barrier::new(2));
        for _ in 0..2 {
            let both_wait = Arc::clone(&both_wait);
            m.authority.during_check(async move {
                both_wait.wait().await;
            });
        }
        let (one, two) = (m.group_deletion_sweep(), m.group_deletion_sweep());
        let until = Instant::now() + Duration::from_secs(60);

        tokio::join!(one.run(until), two.run(until));

        let outcome = if blocked { Blocked } else { Deleted };
        assert_eq!(m.outcome(deletion.operation_id).await, Some(outcome));
        if blocked {
            assert_eq!(m.state_of(group).await, (ACTIVE_GROUP, 3));
        }
        // Whatever a third one thinks, the outcome stays.
        let again = Attempt::Ended {
            outcome,
            by_this_attempt: false,
        };
        let other = if blocked { Deleted } else { Blocked };
        assert_eq!(m.end(&deletion, other).await, again);
        expected.push(if blocked { denied(group) } else { gone(group) });
    }
    assert_eq!(m.ended().await, expected);
}

pub async fn unfinished_deletions_come_in_the_order_of_their_last_move(harness: Harness) {
    let m = Members::new(harness).await;
    let mut groups = Vec::new();
    let mut deletions = Vec::new();
    for _ in 0..3 {
        // Each one begins ten seconds after the one before.
        m.age_group_deletions(Duration::from_secs(10)).await;
        let group = m.group().await;
        groups.push(group);
        deletions.push(m.begin_deletion(group).await);
    }
    assert!(m.unfinished_groups(10).await.is_empty(), "too early");
    m.age_group_deletions(Duration::from_secs(10)).await;
    assert_eq!(m.unfinished_groups(10).await, groups[..1]);
    m.age_group_deletions(Duration::from_secs(20)).await;
    assert_eq!(m.unfinished_groups(10).await, groups);
    assert_eq!(m.unfinished_groups(2).await, groups[..2]);

    let (postponed, log) = logged(m.group_deletions().postpone(&deletions[0])).await;
    postponed.expect("postpone");
    // The write row of the tenant can be the reason for the postponement.
    let [sql] = log.statements()[..] else {
        panic!("one statement, got {log:?}");
    };
    assert!(!sql.contains("user_group_write_state"), "{sql}");
    assert_eq!(m.unfinished_groups(10).await, groups[1..], "it has moved");
    m.end(&deletions[1], Deleted).await;
    m.age_group_deletions(IDLE_AFTER).await;
    assert_eq!(m.unfinished_groups(10).await, [groups[2], groups[0]]);

    // One that is over does not come back.
    let postponed = m.group_deletions().postpone(&deletions[1]).await;
    postponed.expect("postpone");
    assert_eq!(m.unfinished_groups(10).await, [groups[2], groups[0]]);
}

pub async fn the_backlog_counts_what_is_not_over(harness: Harness) {
    let m = Members::new(harness).await;
    let backlog = async || m.group_deletions().backlog().await.expect("count");
    assert_eq!(backlog().await, GroupDeletionBacklog::default());
    let hour = Duration::from_secs(60 * 60);
    let first = m.begin_deletion(m.group().await).await;
    m.age_group_deletions(hour).await;
    let second = m.begin_deletion(m.group().await).await;
    // The answer to a request is no deletion.
    deleted(m.delete_with(m.group().await, 1, Some("k")).await);

    let two = backlog().await;
    assert_eq!(two.unfinished, 2);
    let age = OffsetDateTime::now_utc() - two.oldest.expect("two began");
    assert!(age > time::Duration::minutes(59), "{age}");
    // An attempt that failed does not make it younger.
    m.group_deletions().postpone(&first).await.expect("move");
    assert_eq!(backlog().await, two);

    m.end(&first, Blocked).await;
    let one = backlog().await;
    assert_eq!(one.unfinished, 1);
    assert!(one.oldest > two.oldest);
    m.end(&second, Deleted).await;
    assert_eq!(backlog().await, GroupDeletionBacklog::default());
}

/// Both kinds are parts of the same pass. Here one of them waits for an answer
/// that never comes.
pub async fn neither_kind_of_deletion_holds_up_the_other(harness: Harness) {
    let m = Members::new(harness).await;
    for the_provider_hangs in [true, false] {
        let (group, user) = (m.group().await, m.user());
        let deletion = m.begin_deletion(group).await;
        m.age_group_deletions(IDLE_AFTER).await;
        m.start_user_deletion(user).await;
        m.age_deletion(user, SETTLE_AFTER).await;
        if the_provider_hangs {
            m.idp.meanwhile(std::future::pending());
        } else {
            m.authority.during_check(std::future::pending());
        }
        let (reads, questions) = m.asked();
        let stop = CancellationToken::new();
        let pass = tokio::spawn({
            let (m, stop) = (m.clone(), stop.clone());
            async move { m.sweep_until(&stop).await }
        });

        let finished = async {
            loop {
                let (hangs, finished) = if the_provider_hangs {
                    let outcome = m.outcome(deletion.operation_id).await;
                    (m.asked().0 > reads, outcome.is_some())
                } else {
                    let hangs = m.asked().1 > questions;
                    (hangs, m.deletion(user).await.is_none())
                };
                if hangs && finished {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let finished = tokio::time::timeout(Duration::from_secs(20), finished).await;
        finished.expect("the other kind waits");

        assert!(!pass.is_finished(), "the pass goes on");
        stop.cancel();
        pass.await.expect("join");
        // Nobody holds the lease, and the rest is still due.
        m.sweep().await;
        assert_eq!(m.outcome(deletion.operation_id).await, Some(Deleted));
        assert_eq!(m.deletion(user).await, None);
    }
}

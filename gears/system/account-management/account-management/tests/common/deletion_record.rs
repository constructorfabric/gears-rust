//! The record of a user deletion, and what its phases do to the links of the
//! user: the scenarios that run on `SQLite` and on Postgres.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use account_management::domain::after_commit::AfterCommit;
use account_management::domain::error::DomainError;
use account_management::domain::user::pending_deprovision::DeletionPhase::{
    self, Completed, Confirmed, Pending,
};
use account_management::domain::user::pending_deprovision::{
    AttemptId, Confirmation, DeletionBacklog, PendingDeletion, PendingDeprovisionRepo, SETTLE_AFTER,
};
use account_management::domain::user_group::audit::{AuditActor, RequestedBy};
use account_management::infra::storage::entity::{
    pending_user_deprovisions, tenants, user_group_memberships, user_group_write_state,
};
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, Condition, EntityTrait, QueryFilter};
use toolkit_db::secure::{
    SecureDeleteExt, SecureEntityExt, SecureInsertExt, SecureOnConflict, SecureUpdateExt,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::driver_log::logged;
use super::groups::committed_events;
use super::membership::{Members, asked_by_admin, assert_conflict, assert_fresh};
use super::{DELETED, Harness, SUSPENDED, allow_all};

/// The table as a replica of the release before `m0013` sees it.
mod previous_release {
    use sea_orm::entity::prelude::*;
    use time::OffsetDateTime;
    use toolkit_db_macros::Scopable;
    use uuid::Uuid;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
    #[sea_orm(table_name = "pending_user_deprovisions")]
    #[secure(no_tenant, no_resource, no_owner, no_type)]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant_id: Uuid,
        #[sea_orm(primary_key, auto_increment = false)]
        pub user_id: Uuid,
        pub created_at: OffsetDateTime,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

impl Members {
    pub async fn deletion(&self, user: Uuid) -> Option<PendingDeletion> {
        let found = self.deletions().find(self.tenant, user).await;
        found.expect("read the record")
    }

    pub async fn deletion_phase(&self, user: Uuid) -> Option<DeletionPhase> {
        self.deletion(user).await.map(|deletion| deletion.phase)
    }

    /// Let the record be as if everything about it had happened this much
    /// earlier.
    pub async fn age_deletion(&self, user: Uuid, by: Duration) {
        use pending_user_deprovisions::Column;
        let row = self.deletion(user).await.expect("a record");
        let conn = self.harness.provider.conn().expect("conn");
        pending_user_deprovisions::Entity::update_many()
            .col_expr(Column::CreatedAt, Expr::value(row.created_at - by))
            .col_expr(Column::UpdatedAt, Expr::value(row.updated_at - by))
            .col_expr(
                Column::ConfirmedAt,
                Expr::value(row.confirmed_at.map(|at| at - by)),
            )
            .filter(Column::UserId.eq(user))
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("change the times");
    }

    pub async fn set_status(&self, tenant: Uuid, status: i16) {
        let conn = self.harness.provider.conn().expect("conn");
        tenants::Entity::update_many()
            .col_expr(tenants::Column::Status, Expr::value(status))
            .filter(tenants::Column::Id.eq(tenant))
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("change the status");
    }

    /// What a replica of the previous release does before it asks the provider.
    pub async fn record_like_the_previous_release(&self, user: Uuid) {
        use previous_release::{ActiveModel, Column, Entity};
        let mut on_conflict =
            SecureOnConflict::<Entity>::columns([Column::TenantId, Column::UserId]);
        on_conflict.inner_mut().do_nothing();
        let row = ActiveModel {
            tenant_id: ActiveValue::Set(self.tenant),
            user_id: ActiveValue::Set(user),
            created_at: ActiveValue::NotSet,
        };
        let conn = self.harness.provider.conn().expect("conn");
        let inserted = Entity::insert(row)
            .secure()
            .scope_unchecked(&allow_all())
            .expect("no scope")
            .on_conflict(on_conflict)
            .exec(&conn)
            .await;
        match inserted {
            Ok(_) | Err(toolkit_db::secure::ScopeError::Db(sea_orm::DbErr::RecordNotInserted)) => {}
            Err(err) => panic!("the previous release cannot insert: {err}"),
        }
    }

    /// What it does when the deletion is over.
    async fn clear_like_the_previous_release(&self, user: Uuid) {
        use previous_release::{Column, Entity};
        let key = Condition::all()
            .add(Column::TenantId.eq(self.tenant))
            .add(Column::UserId.eq(user));
        let conn = self.harness.provider.conn().expect("conn");
        Entity::delete_many()
            .filter(key)
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("the previous release deletes");
    }

    /// How many write transactions of the tenant took its write row.
    async fn write_revision(&self, tenant: Uuid) -> i64 {
        let conn = self.harness.provider.conn().expect("conn");
        user_group_write_state::Entity::find()
            .filter(user_group_write_state::Column::TenantId.eq(tenant))
            .secure()
            .scope_with(&allow_all())
            .one(&conn)
            .await
            .expect("read the write row")
            .map_or(0, |row| row.revision)
    }

    async fn unfinished(&self, phase: DeletionPhase, limit: u64) -> Vec<Uuid> {
        let deletions = self.deletions();
        let rows = deletions.unfinished(phase, SETTLE_AFTER, limit).await;
        let rows = rows.expect("read").into_iter();
        rows.map(|row| row.user_id).collect()
    }

    /// The record of the user, which must be there.
    async fn recorded(&self, user: Uuid) -> PendingDeletion {
        self.deletion(user).await.expect("a record")
    }

    async fn begin(&self, user: Uuid, attempt: AttemptId) {
        self.begin_by(user, attempt, &asked_by_admin(self.tenant))
            .await;
    }

    async fn begin_by(&self, user: Uuid, attempt: AttemptId, by: &RequestedBy) {
        let begun = self.deletions().begin(self.tenant, user, attempt, by).await;
        begun.expect("begin");
    }

    async fn refused(&self, user: Uuid, attempt: AttemptId) -> bool {
        let refused = self.deletions().refused(self.tenant, user, attempt).await;
        refused.expect("refused")
    }

    /// The user is gone, and `by` has deleted it. Returns the number of links that
    /// go.
    async fn confirm_by(&self, user: Uuid, by: Option<RequestedBy>) -> u64 {
        let before = self.links_of(user).await;
        let confirmed = self
            .deletions()
            .confirmed(self.tenant, user, by, Box::new(|_| {}))
            .await;
        let confirmed = confirmed.expect("confirmed");
        assert_eq!(
            confirmed,
            Confirmation::CleanupFollows,
            "nobody has finished it"
        );
        before - self.links_of(user).await
    }

    /// The number of links of the user in the tenant.
    async fn links_of(&self, user: Uuid) -> u64 {
        let conn = self.harness.provider.conn().expect("conn");
        user_group_memberships::Entity::find()
            .secure()
            .scope_with(&AccessScope::for_tenant(self.tenant))
            .filter(Condition::all().add(user_group_memberships::Column::UserId.eq(user)))
            .count(&conn)
            .await
            .expect("count")
    }

    async fn confirm(&self, user: Uuid) -> u64 {
        self.confirm_by(user, None).await
    }

    async fn complete(&self, user: Uuid) {
        let completed = self
            .deletions()
            .completed(self.tenant, user, Box::new(|_| {}))
            .await;
        completed.expect("completed");
    }

    async fn not_deleted(&self, read: &PendingDeletion) -> bool {
        let removed = self.deletions().not_deleted(read, Box::new(|_| {})).await;
        removed.expect("not deleted")
    }

    async fn postpone(&self, read: &PendingDeletion) {
        self.deletions().postpone(read).await.expect("postpone");
    }

    async fn expire(&self, limit: u64) -> u64 {
        let expired = self.deletions().delete_expired(limit).await;
        expired.expect("expire")
    }

    async fn backlog(&self) -> DeletionBacklog {
        self.deletions().backlog().await.expect("count")
    }
}

const MINUTE: Duration = Duration::from_secs(60);

/// One test per scenario. `$setup` is a function that returns the harness of a
/// new database and whatever must live as long as the database.
macro_rules! deletion_record_scenarios {
    ($setup:path) => {
        deletion_record_scenarios! { $setup =>
            a_deletion_goes_through_its_phases
            the_first_confirmation_counts
            a_confirmation_does_not_reopen_a_completed_deletion
            a_new_attempt_starts_from_any_phase
            a_second_deletion_has_a_confirmation_of_its_own
            the_record_names_who_has_made_the_last_attempt
            only_a_refusal_of_the_last_attempt_removes_the_record
            a_refusal_after_the_confirmation_changes_nothing
            a_confirmation_removes_the_links_of_this_user_in_this_tenant
            a_confirmation_leaves_the_groups_as_they_are
            a_confirmation_leaves_one_event_for_each_link
            a_confirmation_needs_neither_a_record_nor_a_link
            a_record_belongs_to_one_user_of_one_tenant
            every_step_of_a_deletion_takes_the_write_row_of_the_tenant
            no_deletion_starts_in_a_tenant_that_is_not_active
            a_deletion_ends_in_a_suspended_tenant
            unfinished_deletions_come_in_the_order_of_their_last_progress
            unfinished_deletions_of_a_deleted_tenant_are_left_alone
            a_record_that_has_changed_is_neither_removed_nor_postponed
            a_postponement_looks_at_the_state_the_attempt_and_the_time
            a_record_that_has_not_changed_is_removed
            only_the_call_that_ends_a_deletion_is_told
            completed_deletions_expire_after_five_minutes
            unfinished_deletions_never_expire
            a_replica_of_the_previous_release_writes_and_clears_records
            the_backlog_counts_the_tenants_that_are_not_deleted
        }
    };
    ($setup:path => $($scenario:ident)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $scenario() {
                let (harness, _database) = $setup().await;
                crate::common::deletion_record::$scenario(harness).await;
            }
        )+
    };
}

pub async fn a_deletion_goes_through_its_phases(harness: Harness) {
    let m = Members::new(harness).await;
    let (user, attempt) = (Uuid::new_v4(), AttemptId::issue());

    m.begin(user, attempt).await;
    let pending = m.recorded(user).await;
    let expected = PendingDeletion {
        tenant_id: m.tenant,
        user_id: user,
        phase: Pending,
        attempt_id: Some(attempt),
        requested_by: Some(asked_by_admin(m.tenant)),
        created_at: pending.created_at,
        updated_at: pending.created_at,
        confirmed_at: None,
    };
    assert_eq!(pending, expected);
    // Nothing is confirmed, so nothing is completed.
    m.complete(user).await;
    assert_eq!(m.recorded(user).await, expected);

    m.confirm(user).await;
    let confirmed = m.recorded(user).await;
    let expected = PendingDeletion {
        phase: Confirmed,
        updated_at: confirmed.updated_at,
        confirmed_at: Some(confirmed.updated_at),
        ..expected
    };
    assert_eq!(confirmed, expected);
    assert!(confirmed.updated_at >= pending.updated_at);

    m.complete(user).await;
    let completed = m.recorded(user).await;
    let expected = PendingDeletion {
        phase: Completed,
        updated_at: completed.updated_at,
        ..expected
    };
    assert_eq!(completed, expected);
}

pub async fn the_first_confirmation_counts(harness: Harness) {
    let m = Members::new(harness).await;
    let user = Uuid::new_v4();
    m.start_user_deletion(user).await;
    m.confirm(user).await;
    m.age_deletion(user, MINUTE).await;
    let first = m.recorded(user).await;

    m.confirm(user).await;

    let again = m.recorded(user).await;
    assert_eq!(again.confirmed_at, first.confirmed_at);
    assert_eq!(again.created_at, first.created_at);
    assert!(again.updated_at > first.updated_at, "it is progress");
}

/// Two requests delete the same user. One of them has finished when the other
/// one hears from the provider.
pub async fn a_confirmation_does_not_reopen_a_completed_deletion(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    m.start_user_deletion(user).await;
    m.confirm(user).await;
    m.complete(user).await;
    m.age_deletion(user, MINUTE).await;
    let completed = m.recorded(user).await;
    // Nobody can add it. If there is a link all the same, it must go.
    m.link(m.tenant, group, user).await;

    let confirmed = m
        .deletions()
        .confirmed(m.tenant, user, None, Box::new(|_| {}))
        .await;

    let confirmed = confirmed.expect("confirmed");
    assert_eq!(confirmed, Confirmation::CompletedBefore);
    assert_eq!(m.recorded(user).await, completed);
    assert!(m.of(group).await.is_empty());
}

/// Whatever the phase is, the provider is asked again, so its answer is open.
pub async fn a_new_attempt_starts_from_any_phase(harness: Harness) {
    let m = Members::new(harness).await;
    let [pending, confirmed, completed] = [(); 3].map(|()| Uuid::new_v4());
    for user in [pending, confirmed, completed] {
        m.start_user_deletion(user).await;
    }
    for user in [confirmed, completed] {
        m.confirm(user).await;
    }
    m.complete(completed).await;

    for user in [pending, confirmed, completed] {
        let attempt = AttemptId::issue();
        m.begin(user, attempt).await;
        let row = m.recorded(user).await;
        assert_eq!((row.phase, row.attempt_id), (Pending, Some(attempt)));
    }
}

/// An account can come back with the same id: the static provider makes it from the
/// name of the user. The record of the second deletion must live as long as that of
/// the first one did.
pub async fn a_second_deletion_has_a_confirmation_of_its_own(harness: Harness) {
    let m = Members::new(harness).await;
    let user = Uuid::new_v4();
    m.start_user_deletion(user).await;
    m.confirm(user).await;
    m.complete(user).await;
    m.age_deletion(user, SETTLE_AFTER).await;

    m.start_user_deletion(user).await;
    assert_eq!(
        m.recorded(user).await.confirmed_at,
        None,
        "nobody knows yet"
    );
    m.confirm(user).await;
    m.complete(user).await;

    assert_eq!(m.expire(10).await, 0, "it was confirmed a moment ago");
    assert_eq!(m.deletion_phase(user).await, Some(Completed));
}

/// A confirmation can come from another request, or from the sweep. The record still
/// names who has asked for the deletion, for the lines that follow.
pub async fn the_record_names_who_has_made_the_last_attempt(harness: Harness) {
    let m = Members::new(harness).await;
    let user = Uuid::new_v4();
    let first = RequestedBy {
        actor: AuditActor {
            subject_id: Uuid::new_v4(),
            subject_type: Some("user".to_owned()),
            subject_tenant_id: m.child,
        },
        correlation_id: Some("req-1".to_owned()),
    };
    // Nothing of the first one is left, also where the second one has nothing.
    let last = RequestedBy {
        actor: AuditActor {
            subject_id: Uuid::new_v4(),
            subject_type: None,
            subject_tenant_id: m.tenant,
        },
        correlation_id: None,
    };

    for by in [&first, &last] {
        m.begin_by(user, AttemptId::issue(), by).await;
        assert_eq!(m.recorded(user).await.requested_by.as_ref(), Some(by));
    }
    m.confirm_by(user, Some(first.clone())).await;
    assert_eq!(m.recorded(user).await.requested_by.as_ref(), Some(&last));
    m.complete(user).await;
    assert_eq!(m.recorded(user).await.requested_by, Some(last));

    // Without a record there is nobody else to name.
    let (late, unknown) = (Uuid::new_v4(), Uuid::new_v4());
    m.confirm_by(late, Some(first.clone())).await;
    m.confirm(unknown).await;
    assert_eq!(m.recorded(late).await.requested_by, Some(first));
    assert_eq!(m.recorded(unknown).await.requested_by, None);
}

pub async fn only_a_refusal_of_the_last_attempt_removes_the_record(harness: Harness) {
    let m = Members::new(harness).await;
    let (user, first, last) = (Uuid::new_v4(), AttemptId::issue(), AttemptId::issue());
    m.begin(user, first).await;
    m.begin(user, last).await;

    assert!(!m.refused(user, first).await);
    assert_eq!(m.deletion_phase(user).await, Some(Pending));

    assert!(m.refused(user, last).await);
    assert_eq!(m.deletion(user).await, None);
    assert!(!m.refused(user, last).await, "there is no record");
}

pub async fn a_refusal_after_the_confirmation_changes_nothing(harness: Harness) {
    let m = Members::new(harness).await;
    let (user, attempt) = (Uuid::new_v4(), AttemptId::issue());
    m.begin(user, attempt).await;
    m.confirm(user).await;

    assert!(!m.refused(user, attempt).await);

    assert_eq!(m.deletion_phase(user).await, Some(Confirmed));
}

pub async fn a_confirmation_removes_the_links_of_this_user_in_this_tenant(harness: Harness) {
    let m = Members::new(harness).await;
    let (user, other) = (m.user(), m.user());
    let (active, deleting) = (m.group().await, m.group().await);
    let foreign = m.group_in(m.child).await;
    for group in [active, deleting] {
        m.link(m.tenant, group, user).await;
        m.link(m.tenant, group, other).await;
    }
    // The same id in another tenant is another user.
    m.link(m.child, foreign, user).await;
    m.begin_deletion(deleting).await;
    m.start_user_deletion(user).await;

    assert_eq!(m.confirm(user).await, 2);

    for group in [active, deleting] {
        assert_eq!(m.of(group).await, [other]);
    }
    assert_eq!(m.of(foreign).await, [user]);
}

/// The record of the deletion stops the additions of this user. Those of others
/// go on.
pub async fn a_confirmation_leaves_the_groups_as_they_are(harness: Harness) {
    let m = Members::new(harness).await;
    let user = m.user();
    let groups = [m.group().await, m.group().await];
    let mut before = Vec::new();
    for group in groups {
        m.link(m.tenant, group, user).await;
        before.push(m.stored_group(group).await);
    }

    assert_eq!(m.confirm(user).await, 2);

    for group in before {
        assert_eq!(m.stored_group(group.id).await, group);
    }
}

pub async fn a_confirmation_leaves_one_event_for_each_link(harness: Harness) {
    let m = Members::new(harness).await;
    let user = m.user();
    let mut groups = [m.group().await, m.group().await];
    groups.sort();
    for group in groups {
        m.link(m.tenant, group, user).await;
    }
    let admin = asked_by_admin(m.tenant);

    assert_eq!(m.confirm_by(user, Some(admin.clone())).await, 2);
    // There is nothing left to remove, and so nothing to record.
    assert_eq!(m.confirm(user).await, 0);

    let (provider, outbox) = (&m.harness.provider, &m.harness.outbox);
    let mut events = committed_events(provider, outbox, m.tenant).await;
    // Those of the new groups name no user.
    events.retain(|event| event.user_id.is_some());
    events.sort_by_key(|event| event.group_id);
    assert_eq!(events.len(), groups.len(), "{events:?}");
    for (event, group) in events.iter().zip(groups) {
        assert_eq!(event.operation, "member_removed");
        assert_eq!(event.outcome, "ok");
        assert_eq!((event.group_id, event.user_id), (Some(group), Some(user)));
        assert_eq!(event.actor.as_ref(), Some(&admin.actor));
        assert_eq!(event.correlation_id, admin.correlation_id);
    }
    assert_ne!(events[0].event_id, events[1].event_id);
}

/// The success of an attempt whose record is gone, because a later attempt was
/// refused.
pub async fn a_confirmation_needs_neither_a_record_nor_a_link(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, member, stranger) = (m.group().await, m.user(), Uuid::new_v4());
    m.link(m.tenant, group, member).await;

    assert_eq!(m.confirm(member).await, 1);
    assert_eq!(m.confirm(stranger).await, 0);

    assert!(m.of(group).await.is_empty());
    for user in [member, stranger] {
        let row = m.recorded(user).await;
        assert_eq!((row.phase, row.attempt_id), (Confirmed, None));
        assert_eq!(row.confirmed_at, Some(row.created_at));
    }
}

pub async fn a_record_belongs_to_one_user_of_one_tenant(harness: Harness) {
    let m = Members::new(harness).await;
    let (user, attempt) = (Uuid::new_v4(), AttemptId::issue());
    m.begin(user, attempt).await;
    let elsewhere = Members {
        tenant: m.child,
        ..m.clone()
    };

    assert_eq!(m.deletion(Uuid::new_v4()).await, None);
    assert_eq!(elsewhere.deletion(user).await, None);
    assert!(!elsewhere.refused(user, attempt).await);
    elsewhere.confirm(user).await;

    assert_eq!(m.deletion_phase(user).await, Some(Pending));
}

/// An addition to a user group checks under the write row of the tenant that no
/// deletion of the user is recorded. Every change of a record must take the
/// same row.
pub async fn every_step_of_a_deletion_takes_the_write_row_of_the_tenant(harness: Harness) {
    let m = Members::new(harness).await;
    let (user, attempt) = (Uuid::new_v4(), AttemptId::issue());

    m.begin(user, attempt).await;
    m.refused(user, attempt).await;
    m.begin(user, attempt).await;
    m.not_deleted(&m.recorded(user).await).await;
    m.confirm(user).await;
    m.complete(user).await;

    assert_eq!(m.write_revision(m.tenant).await, 6, "once each");
    assert_eq!(m.write_revision(m.child).await, 0);
}

pub async fn no_deletion_starts_in_a_tenant_that_is_not_active(harness: Harness) {
    let m = Members::new(harness).await;
    let (deletions, user, attempt) = (m.deletions(), Uuid::new_v4(), AttemptId::issue());
    let by = asked_by_admin(m.tenant);
    for status in [SUSPENDED, DELETED] {
        m.set_status(m.tenant, status).await;
        let begun = deletions.begin(m.tenant, user, attempt, &by).await;
        assert!(
            matches!(begun, Err(DomainError::TenantNotActive { .. })),
            "{begun:?}"
        );
    }
    assert_eq!(m.deletion(user).await, None);

    let unknown = Uuid::new_v4();
    let begun = deletions.begin(unknown, user, attempt, &by).await;
    let confirmed = deletions
        .confirmed(unknown, user, None, Box::new(|_| {}))
        .await;
    for result in [begun, confirmed.map(|_links| ())] {
        assert!(
            matches!(result, Err(DomainError::NotFound { .. })),
            "{result:?}"
        );
    }
}

/// The tenant can be suspended while a deletion is on its way.
pub async fn a_deletion_ends_in_a_suspended_tenant(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, attempt) = (m.group().await, AttemptId::issue());
    let (gone, refused, present) = (m.user(), m.user(), m.user());
    m.link(m.tenant, group, gone).await;
    for user in [gone, refused, present] {
        m.begin(user, attempt).await;
    }
    m.set_status(m.tenant, SUSPENDED).await;

    assert!(m.refused(refused, attempt).await);
    m.postpone(&m.recorded(present).await).await;
    assert!(m.not_deleted(&m.recorded(present).await).await);
    assert_eq!(m.confirm(gone).await, 1);
    m.complete(gone).await;

    assert_eq!(m.deletion_phase(gone).await, Some(Completed));
}

pub async fn unfinished_deletions_come_in_the_order_of_their_last_progress(harness: Harness) {
    let m = Members::new(harness).await;
    let [oldest, middle, young, confirmed] = [(); 4].map(|()| Uuid::new_v4());
    for (user, minutes) in [(middle, 6), (young, 4), (oldest, 7), (confirmed, 8)] {
        m.start_user_deletion(user).await;
        if user == confirmed {
            m.confirm(user).await;
        }
        m.age_deletion(user, minutes * MINUTE).await;
    }

    assert_eq!(m.unfinished(Pending, 10).await, [oldest, middle]);
    assert_eq!(m.unfinished(Pending, 1).await, [oldest]);
    assert_eq!(m.unfinished(Confirmed, 10).await, [confirmed]);

    // It failed, so the other one comes first when both are due again.
    m.postpone(&m.recorded(oldest).await).await;
    assert_eq!(m.unfinished(Pending, 10).await, [middle]);
    m.age_deletion(oldest, SETTLE_AFTER).await;
    assert_eq!(m.unfinished(Pending, 10).await, [middle, oldest]);
}

/// They go with their tenant.
pub async fn unfinished_deletions_of_a_deleted_tenant_are_left_alone(harness: Harness) {
    let m = Members::new(harness).await;
    let user = Uuid::new_v4();
    m.start_user_deletion(user).await;
    m.age_deletion(user, SETTLE_AFTER).await;

    m.set_status(m.tenant, SUSPENDED).await;
    assert_eq!(m.unfinished(Pending, 10).await, [user]);
    m.set_status(m.tenant, DELETED).await;
    assert!(m.unfinished(Pending, 10).await.is_empty());
    assert_eq!(m.deletion_phase(user).await, Some(Pending));
}

/// The sweep has read the user while somebody else went on with the deletion.
pub async fn a_record_that_has_changed_is_neither_removed_nor_postponed(harness: Harness) {
    let m = Members::new(harness).await;
    let [again, gone, moved, withdrawn] = [(); 4].map(|()| Uuid::new_v4());
    for user in [again, gone, moved, withdrawn] {
        m.start_user_deletion(user).await;
        let read = m.recorded(user).await;
        if user == again {
            m.start_user_deletion(user).await;
        } else if user == gone {
            m.confirm(user).await;
        } else if user == moved {
            m.age_deletion(user, MINUTE).await;
        } else {
            m.clear_like_the_previous_release(user).await;
        }
        let current = m.deletion(user).await;

        assert!(!m.not_deleted(&read).await);
        m.postpone(&read).await;

        assert_eq!(m.deletion(user).await, current);
    }
}

/// Two changes can have the same time, so it does not say everything.
pub async fn a_postponement_looks_at_the_state_the_attempt_and_the_time(harness: Harness) {
    let m = Members::new(harness).await;
    let user = Uuid::new_v4();
    m.start_user_deletion(user).await;
    m.age_deletion(user, MINUTE).await;
    let current = m.recorded(user).await;

    for other in [
        PendingDeletion {
            phase: Confirmed,
            ..current.clone()
        },
        PendingDeletion {
            attempt_id: Some(AttemptId::issue()),
            ..current.clone()
        },
        PendingDeletion {
            attempt_id: None,
            ..current.clone()
        },
        PendingDeletion {
            updated_at: current.updated_at - MINUTE,
            ..current.clone()
        },
    ] {
        m.postpone(&other).await;
        assert_eq!(m.recorded(user).await, current, "{other:?}");
    }
    let (postponed, log) = logged(m.deletions().postpone(&current)).await;

    postponed.expect("postpone");
    assert!(m.recorded(user).await.updated_at > current.updated_at);
    // The write row of the tenant can be the reason for the failure.
    let [sql] = log.statements()[..] else {
        panic!("one statement, got {log:?}");
    };
    assert!(!sql.contains("user_group_write_state"), "{sql}");
}

pub async fn a_record_that_has_not_changed_is_removed(harness: Harness) {
    let m = Members::new(harness).await;
    let user = Uuid::new_v4();
    m.start_user_deletion(user).await;

    assert!(m.not_deleted(&m.recorded(user).await).await);

    assert_eq!(m.deletion(user).await, None);
}

pub async fn completed_deletions_expire_after_five_minutes(harness: Harness) {
    let m = Members::new(harness).await;
    let [young, old, oldest] = [(); 3].map(|()| Uuid::new_v4());
    for (user, minutes) in [(young, 4), (old, 5), (oldest, 6)] {
        m.start_user_deletion(user).await;
        m.confirm(user).await;
        m.age_deletion(user, minutes * MINUTE).await;
        // The time of the confirmation counts, and not the one of the end.
        m.complete(user).await;
    }

    assert_eq!(m.expire(1).await, 1);
    assert_eq!(m.deletion(oldest).await, None);
    assert_eq!(m.expire(10).await, 1);
    assert_eq!(m.deletion(old).await, None);
    assert_eq!(m.expire(10).await, 0);
    assert_eq!(m.deletion_phase(young).await, Some(Completed));
}

pub async fn unfinished_deletions_never_expire(harness: Harness) {
    let m = Members::new(harness).await;
    let (pending, confirmed) = (Uuid::new_v4(), Uuid::new_v4());
    for user in [pending, confirmed] {
        m.start_user_deletion(user).await;
        if user == confirmed {
            m.confirm(user).await;
        }
        m.age_deletion(user, 365 * 24 * 60 * MINUTE).await;
    }

    assert_eq!(m.expire(10).await, 0);

    assert_eq!(m.deletion_phase(pending).await, Some(Pending));
    assert_eq!(m.deletion_phase(confirmed).await, Some(Confirmed));
}

/// During an update both releases work on the same table.
pub async fn a_replica_of_the_previous_release_writes_and_clears_records(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());

    m.record_like_the_previous_release(user).await;
    let row = m.recorded(user).await;
    assert_eq!((row.phase, row.attempt_id), (Pending, None));
    assert_conflict(m.add(group, user).await, "USER_DELETION_PENDING");
    m.age_deletion(user, SETTLE_AFTER).await;
    assert_eq!(m.unfinished(Pending, 10).await, [user]);

    // Each of them starts on top of the record of the other.
    m.start_user_deletion(user).await;
    let attempt = m.recorded(user).await;
    m.record_like_the_previous_release(user).await;
    assert_eq!(m.recorded(user).await, attempt);

    m.clear_like_the_previous_release(user).await;
    assert_eq!(m.deletion(user).await, None);
    assert_fresh(m.add(group, user).await);
}

pub async fn the_backlog_counts_the_tenants_that_are_not_deleted(harness: Harness) {
    let m = Members::new(harness).await;
    assert_eq!(m.backlog().await, DeletionBacklog::default());
    let [young, old, confirmed, completed] = [(); 4].map(|()| Uuid::new_v4());
    // The completed one is the oldest, and does not count for the age.
    for (user, minutes) in [(young, 1), (old, 2), (confirmed, 3), (completed, 4)] {
        m.start_user_deletion(user).await;
        if [confirmed, completed].contains(&user) {
            m.confirm(user).await;
        }
        if user == completed {
            m.complete(user).await;
        }
        m.age_deletion(user, minutes * MINUTE).await;
    }

    let expected = DeletionBacklog {
        pending: 2,
        confirmed: 1,
        completed: 1,
        oldest_unfinished: Some(m.recorded(confirmed).await.created_at),
    };
    assert_eq!(m.backlog().await, expected);
    m.set_status(m.tenant, SUSPENDED).await;
    assert_eq!(m.backlog().await, expected);
    m.set_status(m.tenant, DELETED).await;
    assert_eq!(m.backlog().await, DeletionBacklog::default());
}

/// A request and the sweep can come to the end of one deletion, in any order.
/// Whoever is told writes the audit line, so it must be exactly one.
pub async fn only_the_call_that_ends_a_deletion_is_told(harness: Harness) {
    let m = Members::new(harness).await;
    let deletions = m.deletions();
    let (completed, user) = (Arc::new(AtomicUsize::new(0)), Uuid::new_v4());
    let tell = |calls: &Arc<AtomicUsize>| -> AfterCommit {
        let calls = Arc::clone(calls);
        Box::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
        })
    };
    let first = Arc::new(AtomicUsize::new(0));
    m.begin(user, AttemptId::issue()).await;
    // Before the confirmation, after it, and once more at the end.
    for (confirmations, ends, total) in [(0, false, 0), (2, true, 1), (1, false, 1)] {
        for _ in 0..confirmations {
            let done = deletions.confirmed(m.tenant, user, None, tell(&first));
            done.await.expect("confirmed");
            assert_eq!(first.load(Ordering::SeqCst), 1, "only the first one");
        }
        let done = deletions.completed(m.tenant, user, tell(&completed));
        assert_eq!(done.await.expect("completed"), ends);
        assert_eq!(completed.load(Ordering::SeqCst), total);
    }

    let forgotten = Arc::new(AtomicUsize::new(0));
    let present = Uuid::new_v4();
    m.begin(present, AttemptId::issue()).await;
    let old = m.recorded(present).await;
    m.begin(present, AttemptId::issue()).await;
    let new = m.recorded(present).await;
    for (read, expected) in [(&old, 0), (&new, 1), (&new, 1)] {
        let removed = deletions.not_deleted(read, tell(&forgotten)).await;
        removed.expect("not deleted");
        assert_eq!(forgotten.load(Ordering::SeqCst), expected);
    }
}

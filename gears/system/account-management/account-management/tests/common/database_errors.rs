//! What the repositories say when the database does not carry out a statement:
//! every statement of user groups and of user deletions, and those of a tenant
//! that both need.

#![allow(dead_code, reason = "each database uses its own part")]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use account_management::domain::error::DomainError;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::user::pending_deprovision::{
    AttemptId, DeletionPhase, PendingDeletion, PendingDeprovisionRepo,
};
use account_management::domain::user_group::audit::AuditActor;
use account_management::domain::user_group::deletion::model::{
    DeletionOutcome, DeletionRequest, GroupDeletion,
};
use account_management::domain::user_group::deletion::repo::GroupDeletionRepo;
use account_management::domain::user_group::grants::GrantMode::Required;
use account_management::domain::user_group::grants::GrantModeRepo;
use account_management::domain::user_group::membership::model::{
    AdmissionLimits, AdmissionSnapshot, LinkFilter,
};
use account_management::domain::user_group::membership::repo::UserGroupMembershipRepo;
use account_management::domain::user_group::model::{NewUserGroup, UserGroupPatch};
use account_management::domain::user_group::orphans::{LinkedUser, LinkedUserRepo};
use account_management::domain::user_group::reader::MembershipReadRepo;
use account_management::domain::user_group::replay::{KeyedOperation, RequestKey};
use account_management::domain::user_group::repo::{ChangeRecord, UserGroupRepo};
use account_management::infra::storage::repo_impl::{
    AmDbProvider, GrantModeRepoImpl, GroupDeletionRepoImpl, LinkedUserRepoImpl,
    MembershipReadRepoImpl, PendingDeprovisionRepoImpl, TenantRepoImpl,
    UserGroupMembershipRepoImpl, UserGroupRepoImpl,
};
use time::OffsetDateTime;
use toolkit_db::outbox::Outbox;
use toolkit_odata::ODataQuery;
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::common::driver_log::logged;
use crate::common::groups::group_name;
use crate::common::membership::{ADMIN, asked_by_admin};
use crate::common::{allow_all, ctx_for_with_subject};

/// Call every method of the repositories in `tenant`, and return the error of
/// each one with its name.
///
/// # Panics
///
/// If one of them succeeds.
#[allow(
    clippy::cognitive_complexity,
    reason = "one flat list of calls, which the macro unfolds"
)]
async fn errors_of_every_statement(
    db: &Arc<AmDbProvider>,
    outbox: &Arc<Outbox>,
    tenant: Uuid,
) -> Vec<(&'static str, DomainError)> {
    let groups = UserGroupRepoImpl::new(Arc::clone(db), Arc::clone(outbox));
    let limits = AdmissionLimits::new(200);
    let members = UserGroupMembershipRepoImpl::new(Arc::clone(db), Arc::clone(outbox), limits);
    let group_deletions = GroupDeletionRepoImpl::new(Arc::clone(db), Arc::clone(outbox));
    let user_deletions = PendingDeprovisionRepoImpl::new(Arc::clone(db), Arc::clone(outbox));
    let reader = MembershipReadRepoImpl::new(Arc::clone(db));
    let linked = LinkedUserRepoImpl::new(Arc::clone(db));
    let modes = GrantModeRepoImpl::new(Arc::clone(db));
    let tenants = TenantRepoImpl::new(Arc::clone(db));

    let ctx = ctx_for_with_subject(tenant, ADMIN);
    let actor = AuditActor::from(&ctx);
    let (scope, all) = (AccessScope::for_tenant(tenant), allow_all());
    let (group, user) = (Uuid::new_v4(), Uuid::new_v4());
    let (create, key) = (KeyedOperation::CreateGroup, "a-key".to_owned());
    let key = RequestKey::new(create, key, &(), None).expect("a valid key");
    let request = key.clone().of(actor.clone(), create);
    let record = ChangeRecord {
        event_id: Uuid::new_v4(),
        requested_by: (&ctx).into(),
        key: Some(key),
    };
    let new = NewUserGroup {
        tenant_id: tenant,
        id: group,
        name: group_name("Night shift"),
    };
    let patch = UserGroupPatch {
        name: Some(group_name("Day shift")),
    };
    let now = OffsetDateTime::now_utc();
    let snapshot = AdmissionSnapshot {
        membership_revision: 0,
        write_revision: 0,
        deadline: now + Duration::from_mins(1),
    };
    let query = ODataQuery::default();
    let deletion = GroupDeletion {
        operation_id: Uuid::new_v4(),
        tenant_id: tenant,
        group_id: group,
        actor: actor.clone(),
        correlation_id: None,
        outcome: None,
    };
    let begin = DeletionRequest {
        tenant_id: tenant,
        group_id: group,
        expected_version: 1,
        actor,
        correlation_id: None,
        replay: None,
    };
    let pending = PendingDeletion {
        tenant_id: tenant,
        user_id: user,
        phase: DeletionPhase::Pending,
        attempt_id: None,
        requested_by: None,
        created_at: now,
        updated_at: now,
        confirmed_at: None,
    };
    let (ids, users) = (BTreeSet::from([group]), BTreeSet::from([user]));
    let (idle, phase) = (Duration::ZERO, DeletionPhase::Confirmed);
    let last = LinkedUser {
        tenant_id: tenant,
        user_id: user,
    };

    macro_rules! errors {
        ($($repo:ident.$method:ident($($argument:expr),* $(,)?)),* $(,)?) => {
            vec![$((
                concat!(stringify!($repo), ".", stringify!($method)),
                Box::pin($repo.$method($($argument),*)).await.map(drop).expect_err(stringify!($method)),
            )),*]
        };
    }
    errors![
        groups.create(&scope, &new, &record),
        groups.update(&scope, tenant, group, 1, &patch, &record),
        groups.find_answer(&scope, tenant, &request),
        groups.find(&scope, tenant, group),
        groups.find_many(&scope, tenant, &ids),
        groups.list(&scope, tenant, &query),
        groups.delete_expired_operations(10),
        members.snapshot(&scope, tenant, group, user, Required, Some(&request)),
        members.commit_addition(&scope, tenant, group, user, Required, &snapshot, &record),
        members.remove(&scope, tenant, group, user, &record),
        members.list(&scope, tenant, &LinkFilter::Users(users.clone()), &query),
        members.delete_old_removals(10),
        group_deletions.begin(&scope, &begin),
        group_deletions.end(&deletion, DeletionOutcome::Deleted, Required, None),
        group_deletions.find(&scope, tenant, deletion.operation_id),
        group_deletions.unfinished(idle, 10),
        group_deletions.postpone(&deletion),
        group_deletions.backlog(),
        reader.group_ids(tenant, user, 10),
        reader.mode_and_state(tenant, group),
        linked.linked_users(last, 10),
        modes.load(),
        modes.groups_after(None),
        user_deletions.begin(tenant, user, AttemptId::issue(), &asked_by_admin(tenant)),
        user_deletions.find(tenant, user),
        user_deletions.refused(tenant, user, AttemptId::issue()),
        user_deletions.confirmed(tenant, user, None, Box::new(|_| {})),
        user_deletions.completed(tenant, user, Box::new(|_| {})),
        user_deletions.not_deleted(&pending, Box::new(|_| {})),
        user_deletions.unfinished(phase, idle, 10),
        user_deletions.postpone(&pending),
        user_deletions.delete_expired(10),
        user_deletions.backlog(),
        tenants.find_by_id(&all, tenant),
        tenants.find_idp_metadata(&all, tenant),
        tenants.schedule_deletion(&all, tenant, user, now, None, Box::new(|_| {})),
        tenants.hard_delete_one(&all, tenant, user, false, Box::new(|_| {})),
    ]
}

/// Nobody can do anything about the tables by asking again. `code` is what the
/// database says about a missing table, and `text` a part of its words.
pub async fn a_missing_table_is_an_internal_error(
    without_tables: Arc<AmDbProvider>,
    outbox: Arc<Outbox>,
    code: &str,
    text: &str,
) {
    let errors = errors_of_every_statement(&without_tables, &outbox, Uuid::new_v4());

    let (errors, log) = logged(Box::pin(errors)).await;

    for (method, err) in &errors {
        assert!(
            matches!(err, DomainError::Internal { .. }),
            "{method}: {err:?}"
        );
        let diagnostic = err.for_log().to_string();
        let expected = format!("database (code {code})");
        assert!(diagnostic.contains(&expected), "{method}: {diagnostic}");
        assert!(!diagnostic.contains(text), "{method}: {diagnostic}");
    }
    let lines = log.lines_of("am.db");
    assert!(lines.len() >= errors.len(), "{log:?}");
    for line in lines {
        assert!(line.contains(&format!("code=\"{code}\"")), "{line}");
        assert!(!line.contains(text), "{line}");
    }
}

/// `limited` has a database that ends every statement.
pub async fn a_statement_that_the_database_has_ended_is_an_outage(
    limited: Arc<AmDbProvider>,
    outbox: Arc<Outbox>,
    tenant: Uuid,
) {
    let errors = Box::pin(errors_of_every_statement(&limited, &outbox, tenant));
    for (method, err) in errors.await {
        assert!(
            matches!(err, DomainError::ServiceUnavailable { .. }),
            "{method}: {err:?}"
        );
    }
}

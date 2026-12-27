//! `UserGroupRepoImpl` against a migrated `SQLite`: versions, unique names,
//! the caller's scope, and the rule that a tenant with a group cannot be
//! deleted. The races that need row locks live in `user_group_repo_pg.rs`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};

use account_management::domain::error::DomainError;
use account_management::domain::metrics::{
    AM_TENANT_WRITE_WAIT, MetricKind, MetricsFacadeBridge, install_facade_bridge,
};
use account_management::domain::tenant::TenantRepo;
use account_management::domain::tenant::model::TenantStatus;
use account_management::domain::tenant::retention::HardDeleteOutcome;
use account_management::domain::user_group::model::{NewUserGroup, UserGroupPatch};
use account_management::infra::storage::entity::{tenants, user_group_write_state, user_groups};
use account_management::infra::storage::repo_impl::AmDbProvider;
use account_management_sdk::{UserGroup, UserGroupState};
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, Condition, EntityTrait, QueryFilter};
use time::OffsetDateTime;
use tokio::sync::Barrier;
use toolkit_db::secure::{SecureEntityExt, SecureUpdateExt, secure_insert};
use toolkit_security::AccessScope;
use uuid::Uuid;

use common::driver_log::logged;
use common::group_deletion::begin_deletion;
use common::groups::{
    UnkeyedGroups, group_name, insert_membership, insert_removal, stored_members, stored_removals,
};
use common::*;

/// How often a race is repeated.
const ROUNDS: u64 = 10;

/// One root tenant and the repository under test.
struct Fixture {
    repo: UnkeyedGroups,
    harness: Harness,
    tenant: Uuid,
}

async fn fixture() -> Fixture {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let tenant = Uuid::new_v4();
    seed_root(&harness, tenant).await;
    Fixture {
        repo: UnkeyedGroups::new(&harness.provider, &harness.outbox),
        harness,
        tenant,
    }
}

impl Fixture {
    fn scope(&self) -> AccessScope {
        AccessScope::for_tenant(self.tenant)
    }

    async fn try_create(&self, name: &str) -> Result<UserGroup, DomainError> {
        self.repo
            .create(&self.scope(), &new_group(self.tenant, name))
            .await
    }

    async fn create(&self, name: &str) -> UserGroup {
        self.try_create(name).await.expect("create")
    }

    async fn update(
        &self,
        group: &UserGroup,
        patch: UserGroupPatch,
    ) -> Result<UserGroup, DomainError> {
        self.repo
            .update(&self.scope(), self.tenant, group.id, group.version, &patch)
            .await
    }

    async fn stored(&self, group_id: Uuid) -> UserGroup {
        self.repo.stored(self.tenant, group_id).await
    }

    async fn membership_revision(&self, group_id: Uuid) -> i64 {
        let group = self.repo.find(&self.scope(), self.tenant, group_id).await;
        let group = group.expect("find").expect("the group is stored");
        group.membership_revision
    }

    async fn delete_tenant(&self, tenant_id: Uuid) -> Result<TenantStatus, DomainError> {
        self.harness
            .repo
            .schedule_deletion(
                &allow_all(),
                tenant_id,
                Uuid::nil(),
                OffsetDateTime::now_utc(),
                None,
                Box::new(|_| {}),
            )
            .await
            .map(|tenant| tenant.status)
    }
}

fn new_group(tenant_id: Uuid, name: &str) -> NewUserGroup {
    NewUserGroup {
        tenant_id,
        id: Uuid::new_v4(),
        name: group_name(name),
    }
}

fn rename(name: &str) -> UserGroupPatch {
    UserGroupPatch {
        name: Some(group_name(name)),
    }
}

async fn write_revision(provider: &AmDbProvider, tenant_id: Uuid) -> Option<i64> {
    let conn = provider.conn().expect("conn");
    user_group_write_state::Entity::find()
        .secure()
        .scope_with(&allow_all())
        .filter(Condition::all().add(user_group_write_state::Column::TenantId.eq(tenant_id)))
        .one(&conn)
        .await
        .expect("read write state")
        .map(|row| row.revision)
}

async fn count_groups(provider: &AmDbProvider, tenant_id: Uuid) -> u64 {
    let conn = provider.conn().expect("conn");
    user_groups::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .count(&conn)
        .await
        .expect("count")
}

fn assert_group_missing(err: &DomainError, group_id: Uuid) {
    let DomainError::UserGroupNotFound { detail, resource } = err else {
        panic!("expected UserGroupNotFound, got {err:?}");
    };
    assert_eq!(resource, &group_id.to_string());
    assert_eq!(detail, &format!("user group {group_id} not found"));
}

fn assert_conflict(err: &DomainError, expected: &str) {
    let DomainError::UserGroupConflict { reason, .. } = err else {
        panic!("expected UserGroupConflict {expected}, got {err:?}");
    };
    assert_eq!(reason.as_wire(), expected);
}

// ---------------------------------------------------------------------
// Create, read and rename
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_created_group_is_active_at_version_1() {
    let f = fixture().await;

    let group = f.create("Operations").await;

    assert_eq!(group.tenant_id, f.tenant);
    assert_eq!(group.name, "Operations");
    assert_eq!(group.state, UserGroupState::Active);
    assert_eq!(group.version, 1);
    assert_eq!(f.membership_revision(group.id).await, 0);
    assert_eq!(group.created_at, group.updated_at);
    assert_eq!(f.stored(group.id).await, group);
}

#[tokio::test]
async fn a_rename_adds_one_to_the_version() {
    let f = fixture().await;
    let group = f.create("Night shift").await;

    let renamed = f.update(&group, rename("Day shift")).await.expect("rename");

    assert_eq!(renamed.name, "Day shift");
    assert_eq!(renamed.version, 2);
    assert_eq!(f.membership_revision(group.id).await, 0);
    assert_eq!(renamed.created_at, group.created_at);
    assert!(renamed.updated_at > group.updated_at);
    assert_eq!(f.stored(group.id).await, renamed);
}

#[tokio::test]
async fn a_stale_version_is_refused_even_when_the_patch_changes_nothing() {
    let f = fixture().await;
    let group = f.create("Night shift").await;
    let current = f.update(&group, rename("Day shift")).await.expect("rename");

    for patch in [rename("Evening shift"), UserGroupPatch::default()] {
        let err = f
            .update(&group, patch)
            .await
            .expect_err("version 1 is stale");
        assert!(
            matches!(err, DomainError::UserGroupPreconditionFailed { .. }),
            "got {err:?}"
        );
    }
    assert_eq!(f.stored(group.id).await, current);
}

#[tokio::test]
async fn a_patch_without_changes_leaves_the_row_alone() {
    let f = fixture().await;
    let group = f.create("Night shift").await;

    for patch in [UserGroupPatch::default(), rename("Night shift")] {
        let answer = f.update(&group, patch).await.expect("nothing to change");
        assert_eq!(answer, group);
    }
    assert_eq!(f.stored(group.id).await, group);
}

#[tokio::test]
async fn a_deleting_group_refuses_edits() {
    let f = fixture().await;
    let group = f.create("Leaving").await;
    begin_deletion(&f.harness, f.tenant, group.id, group.version).await;
    let group = f.stored(group.id).await;

    for patch in [rename("Renamed"), UserGroupPatch::default()] {
        let err = f
            .update(&group, patch)
            .await
            .expect_err("the group is being deleted");
        assert_conflict(&err, "GROUP_DELETING");
    }
    let stored = f.stored(group.id).await;
    assert_eq!(stored.state, UserGroupState::Deleting);
    assert_eq!((stored.name.as_str(), stored.version), ("Leaving", 2));
}

// ---------------------------------------------------------------------
// Unique names
// ---------------------------------------------------------------------

/// A stored name and other spellings of the same name: equal, in another
/// case, and in another case outside ASCII.
const SAME_NAMES: [(&str, &str); 3] = [
    ("Night shift", "Night shift"),
    ("Day shift", "DAY Shift"),
    ("\u{c4}rzte", "\u{e4}rzte"),
];

#[tokio::test]
async fn a_create_with_a_taken_name_is_refused() {
    let f = fixture().await;

    for (stored, wanted) in SAME_NAMES {
        f.create(stored).await;
        let err = f.try_create(wanted).await.expect_err("the name is taken");
        assert_conflict(&err, "GROUP_NAME_TAKEN");
    }
    assert_eq!(count_groups(&f.harness.provider, f.tenant).await, 3);
}

#[tokio::test]
async fn a_rename_to_a_taken_name_is_refused() {
    let f = fixture().await;
    let group = f.create("Group").await;

    for (stored, wanted) in SAME_NAMES {
        f.create(stored).await;
        let err = f
            .update(&group, rename(wanted))
            .await
            .expect_err("the name is taken");
        assert_conflict(&err, "GROUP_NAME_TAKEN");
    }
    assert_eq!(f.stored(group.id).await, group);
}

#[tokio::test]
async fn a_group_may_change_the_case_of_its_own_name() {
    let f = fixture().await;
    let group = f.create("\u{e4}rzte").await;

    let renamed = f
        .update(&group, rename("\u{c4}RZTE"))
        .await
        .expect("the name belongs to this group");

    assert_eq!(renamed.name, "\u{c4}RZTE");
    assert_eq!(renamed.version, 2);
}

#[tokio::test]
async fn a_rename_frees_the_old_name_and_takes_the_new_one() {
    let f = fixture().await;
    let group = f.create("Old").await;

    f.update(&group, rename("New")).await.expect("rename");

    let err = f.try_create("new").await.expect_err("taken now");
    assert_conflict(&err, "GROUP_NAME_TAKEN");
    f.create("old").await;
}

#[tokio::test]
async fn another_tenant_may_use_the_same_name() {
    let f = fixture().await;
    let other = Uuid::new_v4();
    seed_active_child(&f.harness, other, f.tenant, "other", 1).await;
    f.create("Operations").await;

    let group = f
        .repo
        .create(
            &AccessScope::for_tenant(other),
            &new_group(other, "Operations"),
        )
        .await
        .expect("names are unique per tenant");

    assert_eq!(group.name, "Operations");
}

#[tokio::test]
async fn a_deleting_group_still_holds_its_name() {
    let f = fixture().await;
    let deleting = f.create("Leaving").await;
    let other = f.create("Other").await;
    begin_deletion(&f.harness, f.tenant, deleting.id, deleting.version).await;

    let created = f.try_create("leaving").await;
    let renamed = f.update(&other, rename("LEAVING")).await;

    for refusal in [created, renamed] {
        assert_conflict(
            &refusal.expect_err("the group can become active again"),
            "GROUP_NAME_TAKEN",
        );
    }
}

#[tokio::test]
async fn a_name_held_by_a_hidden_group_is_refused_without_details_of_that_group() {
    let f = fixture().await;
    let hidden = f.create("Hidden").await;
    let visible = f.create("Visible").await;

    let err = f
        .repo
        .update(
            &AccessScope::for_resource(visible.id),
            f.tenant,
            visible.id,
            visible.version,
            &rename("hidden"),
        )
        .await
        .expect_err("the name is taken");

    assert_conflict(&err, "GROUP_NAME_TAKEN");
    assert!(!format!("{err:?}").contains(&hidden.id.to_string()));
}

// ---------------------------------------------------------------------
// Scope
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_scope_for_another_tenant_finds_nothing() {
    let f = fixture().await;
    let group = f.create("Operations").await;
    let foreign = AccessScope::for_tenant(Uuid::new_v4());

    let found = f
        .repo
        .find(&foreign, f.tenant, group.id)
        .await
        .expect("find");
    let update = f
        .repo
        .update(&foreign, f.tenant, group.id, group.version, &rename("X"))
        .await
        .expect_err("the group is hidden");

    assert_eq!(found, None);
    assert_group_missing(&update, group.id);
    assert_eq!(f.stored(group.id).await, group);

    // An id that no group has gives the same answers.
    let unknown = Uuid::new_v4();
    let found = f
        .repo
        .find(&f.scope(), f.tenant, unknown)
        .await
        .expect("find");
    let update = f
        .repo
        .update(&f.scope(), f.tenant, unknown, group.version, &rename("X"))
        .await
        .expect_err("there is no such group");

    assert_eq!(found, None);
    assert_group_missing(&update, unknown);
}

// ---------------------------------------------------------------------
// Tenant
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_tenant_that_is_not_active_refuses_writes() {
    let f = fixture().await;
    let suspended = Uuid::new_v4();
    insert_tenant(
        &f.harness.provider,
        suspended,
        Some(f.tenant),
        "suspended",
        SUSPENDED,
        false,
        1,
    )
    .await
    .expect("seed suspended tenant");

    let err = f
        .repo
        .create(
            &AccessScope::for_tenant(suspended),
            &new_group(suspended, "Group"),
        )
        .await
        .expect_err("the tenant is suspended");

    assert!(
        matches!(err, DomainError::TenantNotActive { .. }),
        "got {err:?}"
    );
    assert_eq!(count_groups(&f.harness.provider, suspended).await, 0);
}

#[tokio::test]
async fn an_unknown_tenant_is_not_found() {
    let f = fixture().await;
    let unknown = Uuid::new_v4();

    let err = f
        .repo
        .create(
            &AccessScope::for_tenant(unknown),
            &new_group(unknown, "Group"),
        )
        .await
        .expect_err("no such tenant");

    let DomainError::NotFound { resource, .. } = &err else {
        panic!("expected NotFound, got {err:?}");
    };
    assert_eq!(resource, &unknown.to_string());
}

#[tokio::test]
async fn every_write_advances_the_write_revision_of_its_tenant() {
    let f = fixture().await;
    assert_eq!(write_revision(&f.harness.provider, f.tenant).await, None);

    let group = f.create("Operations").await;
    assert_eq!(write_revision(&f.harness.provider, f.tenant).await, Some(1));

    f.update(&group, rename("Support")).await.expect("rename");
    assert_eq!(write_revision(&f.harness.provider, f.tenant).await, Some(2));
}

#[tokio::test]
async fn a_tenant_with_a_group_cannot_be_deleted() {
    let f = fixture().await;
    let group = f.create("Operations").await;
    // A group on its way out still blocks.
    begin_deletion(&f.harness, f.tenant, group.id, group.version).await;

    let err = f
        .delete_tenant(f.tenant)
        .await
        .expect_err("the tenant has a group");

    let DomainError::TenantHasResources { blocker } = &err else {
        panic!("expected TenantHasResources, got {err:?}");
    };
    assert_eq!(blocker, "a user group remains");
    let tenant = fetch_tenant(&f.harness.provider, f.tenant)
        .await
        .expect("read tenant")
        .expect("the tenant is stored");
    assert_eq!(tenant.status, ACTIVE);
}

#[tokio::test]
async fn a_tenant_without_a_group_is_deleted_whatever_other_tenants_have() {
    let f = fixture().await;
    let child = Uuid::new_v4();
    seed_active_child(&f.harness, child, f.tenant, "child", 1).await;
    f.create("Group of the other tenant").await;

    let status = f.delete_tenant(child).await.expect("no group in the child");

    assert_eq!(status, TenantStatus::Deleted);
}

#[tokio::test]
async fn a_repeated_tenant_deletion_answers_before_the_group_check() {
    let f = fixture().await;
    let child = Uuid::new_v4();
    seed_active_child(&f.harness, child, f.tenant, "child", 1).await;
    f.repo
        .create(&AccessScope::for_tenant(child), &new_group(child, "Group"))
        .await
        .expect("create");
    // No supported path leaves a group in a deleted tenant.
    let conn = f.harness.provider.conn().expect("conn");
    tenants::Entity::update_many()
        .col_expr(tenants::Column::Status, Expr::value(DELETED))
        .filter(tenants::Column::Id.eq(child))
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await
        .expect("mark deleted");

    let status = f.delete_tenant(child).await.expect("already deleted");

    assert_eq!(status, TenantStatus::Deleted);
}

#[tokio::test]
async fn hard_deletion_removes_the_write_row_of_the_tenant_only() {
    let f = fixture().await;
    let child = Uuid::new_v4();
    seed_active_child(&f.harness, child, f.tenant, "child", 1).await;
    f.create("Group of the other tenant").await;
    f.delete_tenant(child).await.expect("soft delete");
    assert_eq!(write_revision(&f.harness.provider, child).await, Some(1));
    let worker = Uuid::new_v4();
    stamp_retention_claim(
        &f.harness.provider,
        child,
        worker,
        OffsetDateTime::now_utc(),
    )
    .await
    .expect("claim");

    let (repo, scope) = (&f.harness.repo, allow_all());
    let hard_deletion = repo.hard_delete_one(&scope, child, worker, false, Box::new(|_| {}));
    let (outcome, log) = logged(hard_deletion).await;

    assert_eq!(outcome.expect("hard delete"), HardDeleteOutcome::Cleaned);
    assert!(log.lines_of("am.retention").is_empty(), "{log:?}");
    assert_eq!(write_revision(&f.harness.provider, child).await, None);
    assert_eq!(write_revision(&f.harness.provider, f.tenant).await, Some(1));
}

/// An AM replica from before user groups existed deletes a tenant without a
/// look at its groups. The row of such a tenant must still go away, or every
/// retention tick repeats the cleanup hooks and the `IdP` calls for it.
#[tokio::test]
async fn a_deleted_tenant_that_still_has_a_group_is_hard_deleted() {
    let f = fixture().await;
    let child = Uuid::new_v4();
    seed_active_child(&f.harness, child, f.tenant, "child", 1).await;
    let group = f
        .repo
        .create(&AccessScope::for_tenant(child), &new_group(child, "Group"))
        .await
        .expect("create");
    let user = Uuid::new_v4();
    insert_membership(&f.harness.provider, child, group.id, user).await;
    begin_deletion(&f.harness, child, group.id, group.version).await;
    f.repo
        .create(
            &AccessScope::for_tenant(child),
            &new_group(child, "Another"),
        )
        .await
        .expect("create");
    let other = f.create("Group of the other tenant").await;
    insert_membership(&f.harness.provider, f.tenant, other.id, user).await;
    insert_removal(&f.harness.provider, child, group.id, user).await;
    insert_removal(&f.harness.provider, f.tenant, other.id, user).await;
    let worker = Uuid::new_v4();
    let now = OffsetDateTime::now_utc();
    let conn = f.harness.provider.conn().expect("conn");
    tenants::Entity::update_many()
        .col_expr(tenants::Column::Status, Expr::value(DELETED))
        .col_expr(tenants::Column::DeletedAt, Expr::value(Some(now)))
        .filter(tenants::Column::Id.eq(child))
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await
        .expect("delete the tenant like an old replica");
    stamp_retention_claim(&f.harness.provider, child, worker, now)
        .await
        .expect("claim");

    let (repo, scope) = (&f.harness.repo, allow_all());
    let hard_deletion = repo.hard_delete_one(&scope, child, worker, false, Box::new(|_| {}));
    let (outcome, log) = logged(hard_deletion).await;

    assert_eq!(outcome.expect("hard delete"), HardDeleteOutcome::Cleaned);
    // Nobody was asked about the roles of these groups, so an operator hears of them.
    let [line] = log.lines_of("am.retention")[..] else {
        panic!("one line, got {:?}", log.lines_of("am.retention"));
    };
    for part in [
        format!("tenant_id={child}"),
        "groups=2 members=1".to_owned(),
    ] {
        assert!(line.contains(&part), "no `{part}` in: {line}");
    }
    assert!(!line.contains(&user.to_string()), "{line}");
    let tenant = fetch_tenant(&f.harness.provider, child).await;
    assert_eq!(tenant.expect("read tenant"), None);
    assert_eq!(count_groups(&f.harness.provider, child).await, 0);
    assert_eq!(count_groups(&f.harness.provider, f.tenant).await, 1);
    assert!(stored_members(&f.harness.provider, child).await.is_empty());
    assert_eq!(stored_members(&f.harness.provider, f.tenant).await, [user]);
    let removals = stored_removals(&f.harness.provider).await;
    let removals: Vec<_> = removals.iter().map(|row| row.tenant_id).collect();
    assert_eq!(removals, [f.tenant]);
}

// ---------------------------------------------------------------------
// Several connections
// ---------------------------------------------------------------------

/// The other tests share one connection, so their writers never meet.
async fn file_backed(dir: &tempfile::TempDir) -> (Arc<UnkeyedGroups>, Arc<AmDbProvider>, Uuid) {
    let harness = setup_sqlite_file(dir).await.expect("setup_sqlite_file");
    let tenant = Uuid::new_v4();
    seed_root(&harness, tenant).await;
    let repo = UnkeyedGroups::new(&harness.provider, &harness.outbox);
    (Arc::new(repo), harness.provider, tenant)
}

/// Run two writes at the same moment and require that one of them wins and
/// the other one is refused because the name is taken.
async fn one_wins_the_name<F>(writes: [F; 2])
where
    F: Future<Output = Result<UserGroup, DomainError>> + Send + 'static,
{
    let start = Arc::new(Barrier::new(2));
    let tasks = writes.map(|write| {
        let start = Arc::clone(&start);
        tokio::spawn(async move {
            start.wait().await;
            write.await
        })
    });
    let mut winners = 0;
    for task in tasks {
        match task.await.expect("join") {
            Ok(_) => winners += 1,
            Err(err) => assert_conflict(&err, "GROUP_NAME_TAKEN"),
        }
    }
    assert_eq!(winners, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_creates_with_one_name_end_with_one_group() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (repo, provider, tenant) = file_backed(&dir).await;

    for round in 0..ROUNDS {
        let creates = ["Group", "GROUP"].map(|name| {
            let repo = Arc::clone(&repo);
            let group = new_group(tenant, &format!("{name} {round}"));
            async move { repo.create(&AccessScope::for_tenant(tenant), &group).await }
        });
        one_wins_the_name(creates).await;
    }
    assert_eq!(count_groups(&provider, tenant).await, ROUNDS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_renames_to_one_name_end_with_one_rename() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (repo, _provider, tenant) = file_backed(&dir).await;
    let scope = AccessScope::for_tenant(tenant);

    for round in 0..ROUNDS {
        let mut groups = Vec::new();
        for name in ["first", "second"] {
            let group = new_group(tenant, &format!("{name} {round}"));
            groups.push(repo.create(&scope, &group).await.expect("create").id);
        }
        let renames = [(groups[0], "Shared"), (groups[1], "SHARED")].map(|(group_id, name)| {
            let repo = Arc::clone(&repo);
            let patch = rename(&format!("{name} {round}"));
            async move {
                repo.update(
                    &AccessScope::for_tenant(tenant),
                    tenant,
                    group_id,
                    1,
                    &patch,
                )
                .await
            }
        });
        one_wins_the_name(renames).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_waits_for_a_writer_that_outlasts_every_retry() {
    // All retries together back off for at most 150 ms. A transaction that
    // read before its first write would fail at once on each attempt.
    const HOLD: std::time::Duration = std::time::Duration::from_millis(600);
    let dir = tempfile::tempdir().expect("temp dir");
    let (repo, provider, tenant) = file_backed(&dir).await;
    let (locked, is_locked) = tokio::sync::oneshot::channel();
    let holder = {
        let db = provider.db();
        tokio::spawn(async move {
            db.transaction_ref_mapped(|tx| {
                Box::pin(async move {
                    secure_insert::<user_group_write_state::Entity>(
                        user_group_write_state::ActiveModel {
                            tenant_id: ActiveValue::Set(tenant),
                            revision: ActiveValue::Set(1),
                        },
                        &allow_all(),
                        tx,
                    )
                    .await
                    .expect("take the write lock");
                    locked.send(()).expect("the test waits");
                    tokio::time::sleep(HOLD).await;
                    Ok::<_, DomainError>(())
                })
            })
            .await
        })
    };
    is_locked.await.expect("the lock is taken");

    repo.create(
        &AccessScope::for_tenant(tenant),
        &new_group(tenant, "Group"),
    )
    .await
    .expect("the write waits for its turn");

    holder.await.expect("join").expect("commit");
    assert_eq!(write_revision(&provider, tenant).await, Some(2));
}

/// The labels of every wait of a writer in this process.
#[derive(Default)]
struct Waits(Mutex<Vec<(String, String)>>);

impl MetricsFacadeBridge for Waits {
    fn emit(&self, _: &'static str, _: MetricKind, _: &[(&'static str, &str)]) {}

    fn emit_gauge(&self, _: &'static str, _: i64, _: &[(&'static str, &str)]) {}

    fn emit_histogram(&self, family: &'static str, _: f64, labels: &[(&'static str, &str)]) {
        if family == AM_TENANT_WRITE_WAIT {
            let [("limit", limit), ("outcome", outcome)] = labels else {
                panic!("other labels: {labels:?}");
            };
            let wait = (limit.to_string(), outcome.to_string());
            self.0.lock().unwrap().push(wait);
        }
    }
}

/// The other tests of this file write in the same process. So this one only
/// looks for what it must find.
#[tokio::test]
async fn the_waits_of_a_writer_are_measured() {
    let waits = Arc::new(Waits::default());
    install_facade_bridge(Arc::clone(&waits) as _);
    let f = fixture().await;

    f.create("Group").await;

    let waits = waits.0.lock().unwrap();
    for limit in ["tenant", "pool"] {
        let expected = (limit.to_owned(), "admitted".to_owned());
        assert!(waits.contains(&expected), "{limit}: {waits:?}");
    }
}

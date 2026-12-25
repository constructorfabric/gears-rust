//! `UserGroupRepoImpl` against a real Postgres: writers that race for one
//! tenant, and the parts that depend on the database. The rules themselves are
//! covered by `user_group_repo_sqlite.rs`.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test user_group_repo_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use account_management::Migrator;
use account_management::domain::error::DomainError;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::user_group::model::{
    NewUserGroup, UserGroupModel, UserGroupPatch, UserGroupState,
};
use account_management::domain::user_group::repo::UserGroupRepo;
use account_management::infra::storage::entity::user_groups;
use account_management::infra::storage::repo_impl::UserGroupRepoImpl;
use sea_orm::{ActiveValue, EntityTrait};
use sea_orm_migration::{MigratorTrait, SchemaManager};
use time::OffsetDateTime;
use tokio::sync::Barrier;
use toolkit_db::secure::{SecureEntityExt, secure_insert};
use toolkit_odata::{CursorV1, ODataQuery, parse_filter_string};
use toolkit_security::AccessScope;
use uuid::Uuid;

use common::pg::{PgHarness, bring_up_postgres};
use common::*;

const ROUNDS: usize = 20;

/// Postgres with a root tenant, and the repository under test.
async fn setup() -> (PgHarness, Arc<UserGroupRepoImpl>, Uuid) {
    let harness = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    let root = Uuid::new_v4();
    insert_tenant(&harness.provider, root, None, "root", ACTIVE, false, 0)
        .await
        .expect("seed root");
    insert_closure(&harness.provider, root, root, 0, ACTIVE)
        .await
        .expect("seed root self-row");
    let repo = Arc::new(UserGroupRepoImpl::new(Arc::clone(&harness.provider)));
    (harness, repo, root)
}

async fn seed_child_tenant(h: &PgHarness, root: Uuid) -> Uuid {
    let child = Uuid::new_v4();
    insert_tenant(&h.provider, child, Some(root), "child", ACTIVE, false, 1)
        .await
        .expect("seed child");
    for ancestor in [child, root] {
        insert_closure(&h.provider, ancestor, child, 0, ACTIVE)
            .await
            .expect("seed closure");
    }
    child
}

fn new_group(tenant_id: Uuid, name: &str) -> NewUserGroup {
    NewUserGroup {
        tenant_id,
        id: Uuid::new_v4(),
        name: name.to_owned(),
    }
}

async fn create(repo: &UserGroupRepoImpl, tenant_id: Uuid, name: &str) -> UserGroupModel {
    repo.create(
        &AccessScope::for_tenant(tenant_id),
        &new_group(tenant_id, name),
    )
    .await
    .expect("create")
}

/// A row for writes that bypass the repository.
fn raw_group(tenant_id: Uuid, name: &str) -> user_groups::ActiveModel {
    let now = OffsetDateTime::now_utc();
    user_groups::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(Uuid::new_v4()),
        name: ActiveValue::Set(name.to_owned()),
        name_key: ActiveValue::Set(name.to_lowercase()),
        state: ActiveValue::Set(UserGroupState::Active.as_smallint()),
        version: ActiveValue::Set(1),
        membership_revision: ActiveValue::Set(0),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
    }
}

async fn stored_groups(h: &PgHarness, tenant_id: Uuid) -> Vec<user_groups::Model> {
    let conn = h.provider.conn().expect("conn");
    user_groups::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .all(&conn)
        .await
        .expect("read groups")
}

fn assert_name_taken(err: &DomainError) {
    assert!(
        matches!(
            err,
            DomainError::UserGroupConflict {
                reason: "GROUP_NAME_TAKEN",
                ..
            }
        ),
        "got {err:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_renames_of_one_version_end_with_one_rename() {
    let (h, repo, tenant) = setup().await;

    for round in 0..ROUNDS {
        let group = create(&repo, tenant, &format!("Group {round}")).await;

        let start = Arc::new(Barrier::new(2));
        let renames = ["first", "second"].map(|writer| {
            let (repo, start) = (Arc::clone(&repo), Arc::clone(&start));
            let patch = UserGroupPatch {
                name: Some(format!("{writer} {round}")),
            };
            tokio::spawn(async move {
                start.wait().await;
                repo.update(
                    &AccessScope::for_tenant(tenant),
                    tenant,
                    group.id,
                    group.version,
                    &patch,
                )
                .await
            })
        });
        let mut accepted = Vec::new();
        let mut refusals = Vec::new();
        for task in renames {
            match task.await.expect("join") {
                Ok(group) => accepted.push(group),
                Err(err) => refusals.push(err),
            }
        }

        assert_eq!(refusals.len(), 1, "round {round}: {refusals:?}");
        assert!(
            matches!(refusals[0], DomainError::UserGroupPreconditionFailed { .. }),
            "round {round}: {refusals:?}"
        );
        let stored = stored_groups(&h, tenant)
            .await
            .into_iter()
            .find(|row| row.id == group.id)
            .expect("the group is stored");
        assert_eq!((stored.name, stored.version), (accepted[0].name.clone(), 2));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_parallel_creates_in_one_tenant_all_succeed() {
    let (h, repo, tenant) = setup().await;

    let start = Arc::new(Barrier::new(20));
    let creates: Vec<_> = (0..20)
        .map(|n| {
            let (repo, start) = (Arc::clone(&repo), Arc::clone(&start));
            tokio::spawn(async move {
                let group = new_group(tenant, &format!("group {n}"));
                start.wait().await;
                repo.create(&AccessScope::for_tenant(tenant), &group).await
            })
        })
        .collect();
    for task in creates {
        task.await.expect("join").expect("create");
    }

    assert_eq!(stored_groups(&h, tenant).await.len(), 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_creates_with_one_name_end_with_one_group() {
    let (h, repo, tenant) = setup().await;

    for round in 0..ROUNDS {
        let start = Arc::new(Barrier::new(2));
        let creates = [format!("Group {round}"), format!("GROUP {round}")].map(|name| {
            let (repo, start) = (Arc::clone(&repo), Arc::clone(&start));
            tokio::spawn(async move {
                let group = new_group(tenant, &name);
                start.wait().await;
                repo.create(&AccessScope::for_tenant(tenant), &group).await
            })
        });
        let mut refusals = Vec::new();
        for task in creates {
            if let Err(err) = task.await.expect("join") {
                refusals.push(err);
            }
        }

        assert_eq!(refusals.len(), 1, "round {round}: {refusals:?}");
        assert_name_taken(&refusals[0]);
        assert_eq!(stored_groups(&h, tenant).await.len(), round + 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_unique_index_refuses_a_name_that_the_check_could_not_see() {
    let (h, repo, tenant) = setup().await;
    let (inserted, is_inserted) = tokio::sync::oneshot::channel();
    // A writer that skips the write row and keeps its insert uncommitted. The
    // check of the create below cannot see the row, but the index waits for it.
    let holder = {
        let db = h.provider.db();
        tokio::spawn(async move {
            db.transaction_ref_mapped(|tx| {
                Box::pin(async move {
                    secure_insert::<user_groups::Entity>(
                        raw_group(tenant, "Group"),
                        &allow_all(),
                        tx,
                    )
                    .await
                    .expect("raw insert");
                    inserted.send(()).expect("the test waits");
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    Ok::<_, DomainError>(())
                })
            })
            .await
        })
    };
    is_inserted.await.expect("the row is inserted");

    let err = repo
        .create(
            &AccessScope::for_tenant(tenant),
            &new_group(tenant, "group"),
        )
        .await
        .expect_err("the name is taken");

    holder.await.expect("join").expect("commit");
    assert_name_taken(&err);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_that_races_the_tenant_deletion_leaves_no_group_in_a_deleted_tenant() {
    let (h, repo, root) = setup().await;

    for round in 0..ROUNDS {
        let tenant = seed_child_tenant(&h, root).await;

        let start = Arc::new(Barrier::new(2));
        let creation = {
            let (repo, start) = (Arc::clone(&repo), Arc::clone(&start));
            tokio::spawn(async move {
                let group = new_group(tenant, "Group");
                start.wait().await;
                repo.create(&AccessScope::for_tenant(tenant), &group).await
            })
        };
        let deletion = {
            let (tenants, start) = (Arc::clone(&h.repo), Arc::clone(&start));
            tokio::spawn(async move {
                start.wait().await;
                tenants
                    .schedule_deletion(
                        &allow_all(),
                        tenant,
                        Uuid::nil(),
                        OffsetDateTime::now_utc(),
                        None,
                    )
                    .await
            })
        };
        let created = creation.await.expect("join");
        let deleted = deletion.await.expect("join");

        let groups = stored_groups(&h, tenant).await.len();
        let status = fetch_tenant(&h.provider, tenant)
            .await
            .expect("read tenant")
            .expect("the tenant is stored")
            .status;
        match (&created, &deleted) {
            (Ok(_), Err(DomainError::TenantHasResources { .. })) => {
                assert_eq!((groups, status), (1, ACTIVE), "round {round}");
            }
            (Err(DomainError::Validation { .. }), Ok(_)) => {
                assert_eq!((groups, status), (0, DELETED), "round {round}");
            }
            _ => panic!(
                "round {round}: created {created:?}, deleted {deleted:?}, \
                 {groups} groups, status {status}"
            ),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_written_group_is_answered_as_postgres_stores_it() {
    let (_h, repo, tenant) = setup().await;
    let scope = AccessScope::for_tenant(tenant);
    let group = create(&repo, tenant, "Group").await;
    assert_eq!(
        repo.find(&scope, tenant, group.id).await.expect("find"),
        Some(group.clone())
    );

    let patch = UserGroupPatch {
        name: Some("Renamed".to_owned()),
    };
    let updated = repo
        .update(&scope, tenant, group.id, group.version, &patch)
        .await
        .expect("rename");

    assert_eq!(updated.name, "Renamed");
    assert_eq!(updated.version, 2);
    assert_eq!(
        repo.find(&scope, tenant, group.id).await.expect("find"),
        Some(updated)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_tenant_is_not_found_for_a_create_and_a_deletion() {
    // The write row references the tenant, so its insert is what fails.
    let (h, repo, _root) = setup().await;
    let unknown = Uuid::new_v4();

    let created = repo
        .create(
            &AccessScope::for_tenant(unknown),
            &new_group(unknown, "Group"),
        )
        .await
        .expect_err("no such tenant");
    let deleted = h
        .repo
        .schedule_deletion(
            &allow_all(),
            unknown,
            Uuid::nil(),
            OffsetDateTime::now_utc(),
            None,
        )
        .await
        .expect_err("no such tenant");

    for err in [created, deleted] {
        let DomainError::NotFound { resource, .. } = &err else {
            panic!("expected NotFound, got {err:?}");
        };
        assert_eq!(resource, &unknown.to_string());
    }
}

/// The cursor compares names as the database sorts them, whatever its
/// collation is.
#[tokio::test]
async fn pages_visit_each_group_once() {
    let (_h, repo, tenant) = setup().await;
    let scope = AccessScope::for_tenant(tenant);
    let mut stored = Vec::new();
    for name in ["delta", "Alpha", "\u{c4}rzte", "charlie", "Bravo"] {
        stored.push(create(&repo, tenant, name).await.id);
    }

    let mut visited = Vec::new();
    let mut query = ODataQuery::new().with_limit(2);
    loop {
        let page = repo.list(&scope, tenant, &query).await.expect("list");
        assert!(page.items.len() <= 2);
        visited.extend(page.items.into_iter().map(|group| group.id));
        let Some(cursor) = page.page_info.next_cursor else {
            break;
        };
        assert!(visited.len() <= stored.len(), "the walk does not end");
        let cursor = CursorV1::decode(&cursor).expect("cursor");
        query = ODataQuery::new().with_limit(2).with_cursor(cursor);
    }

    assert_eq!(visited.len(), stored.len());
    assert_eq!(sorted(visited), sorted(stored));
}

/// `SQLite` ignores the case of ASCII letters in the last three.
#[tokio::test]
async fn every_filter_on_the_name_regards_letter_case() {
    let (_h, repo, tenant) = setup().await;
    let scope = AccessScope::for_tenant(tenant);
    create(&repo, tenant, "alpha").await;

    for (filter, matches) in [
        ("name eq 'alpha'", 1),
        ("name eq 'ALPHA'", 0),
        ("name in ('ALPHA')", 0),
        ("contains(name,'lph')", 1),
        ("contains(name,'LPH')", 0),
        ("startswith(name,'AL')", 0),
        ("endswith(name,'PHA')", 0),
    ] {
        let parsed = parse_filter_string(filter).expect("filter").into_expr();
        let query = ODataQuery::new().with_filter(parsed);
        let page = repo.list(&scope, tenant, &query).await.expect("list");
        assert_eq!(page.items.len(), matches, "{filter}");
    }
}

#[tokio::test]
async fn m0010_up_down_up_roundtrip() {
    let (h, repo, tenant) = setup().await;
    create(&repo, tenant, "Before").await;
    let manager = SchemaManager::new(&h.ddl_conn);
    let m0010 = Migrator::migrations().remove(9);
    assert_eq!(m0010.name(), "m0010_create_user_groups");

    m0010.down(&manager).await.expect("down");
    for table in ["user_groups", "user_group_write_state"] {
        let exists = manager.has_table(table).await.expect("probe");
        assert!(!exists, "{table} MUST be gone after the rollback");
    }

    m0010.up(&manager).await.expect("up again");
    let group = create(&repo, tenant, "Before").await;
    assert_eq!(stored_groups(&h, tenant).await.len(), 1);
    assert_eq!(group.version, 1);
}

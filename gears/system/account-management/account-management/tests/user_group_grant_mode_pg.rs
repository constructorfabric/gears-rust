//! The grant mode and the memberships of user groups against a real Postgres:
//! the parts that depend on the database. The rules themselves are covered by
//! `user_group_grant_mode_sqlite.rs`.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test user_group_grant_mode_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use account_management::Migrator;
use account_management::domain::user_group::grants::{GrantMode, GrantModeRepo, GroupRef};
use account_management::domain::user_group::model::NewUserGroup;
use account_management::infra::storage::repo_impl::GrantModeRepoImpl;
use sea_orm::ConnectionTrait;
use sea_orm_migration::{MigratorTrait, SchemaManager};
use toolkit_security::AccessScope;
use uuid::Uuid;

use GrantMode::{Disabled, Required};
use common::grant_authority::assert_one_mode_is_left;
use common::groups::{UnkeyedGroups, insert_membership, stored_members};
use common::pg::{PgHarness, bring_up_postgres};
use common::*;

async fn setup() -> (PgHarness, GrantModeRepoImpl) {
    let harness = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    let modes = GrantModeRepoImpl::new(Arc::clone(&harness.provider));
    (harness, modes)
}

async fn seed_tenant(h: &PgHarness) -> Uuid {
    let tenant = Uuid::new_v4();
    insert_tenant(&h.provider, tenant, None, "root", ACTIVE, false, 0)
        .await
        .expect("seed tenant");
    insert_closure(&h.provider, tenant, tenant, 0, ACTIVE)
        .await
        .expect("seed self-row");
    tenant
}

async fn create_group(h: &PgHarness, tenant_id: Uuid, name: &str) -> GroupRef {
    let group = NewUserGroup {
        tenant_id,
        id: Uuid::new_v4(),
        name: name.to_owned(),
    };
    UnkeyedGroups::new(&h.provider, &h.outbox)
        .create(&AccessScope::for_tenant(tenant_id), &group)
        .await
        .expect("create");
    GroupRef {
        tenant_id,
        group_id: group.id,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_processes_that_change_the_mode_at_once_end_with_one_mode() {
    let (h, modes) = setup().await;
    let clear = async || {
        h.ddl_conn
            .execute_unprepared("DELETE FROM user_group_grant_mode")
            .await
            .expect("clear");
    };
    for _ in 0..10 {
        for (stored, configured) in [
            (None, [Required, Disabled]),
            (None, [Required, Required]),
            (Some(Disabled), [Required, Required]),
            (Some(Required), [Disabled, Disabled]),
        ] {
            clear().await;
            if let Some(mode) = stored {
                modes.store_first(mode).await.expect("store");
            }

            assert_one_mode_is_left(&h.provider, stored, configured).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mode_changes_only_from_the_expected_one() {
    let (_h, modes) = setup().await;
    assert_eq!(modes.load().await.expect("load"), None);

    assert_eq!(modes.store_first(Disabled).await.expect("store"), Disabled);
    assert_eq!(modes.store_first(Required).await.expect("store"), Disabled);

    assert!(!modes.change(Required, Disabled).await.expect("change"));
    assert!(modes.change(Disabled, Required).await.expect("change"));
    assert_eq!(modes.load().await.expect("load"), Some(Required));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_groups_are_read_in_the_order_of_postgres() {
    let (h, modes) = setup().await;
    let tenant = seed_tenant(&h).await;
    let mut stored = Vec::new();
    for n in 0..5 {
        stored.push(create_group(&h, tenant, &format!("group {n}")).await);
    }
    stored.sort_unstable_by_key(|group| group.group_id);

    assert_eq!(modes.groups_after(None).await.expect("page"), stored);
    for (n, group) in stored.iter().enumerate() {
        let rest = modes.groups_after(Some(group.group_id)).await;
        assert_eq!(rest.expect("page"), stored[n + 1..]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m0012_checks_links_and_mode_and_survives_a_round_trip() {
    let (h, modes) = setup().await;
    let tenant = seed_tenant(&h).await;
    let group = create_group(&h, tenant, "Group").await.group_id;
    let user = Uuid::new_v4();
    insert_membership(&h.provider, tenant, group, user).await;
    let link = |tenant: Uuid, group: Uuid, user: Uuid| {
        format!("INSERT INTO user_group_memberships VALUES ('{tenant}', '{group}', '{user}')")
    };
    for (what, sql) in [
        ("a second link", link(tenant, group, user)),
        ("an unknown group", link(tenant, Uuid::new_v4(), user)),
        ("another tenant", link(Uuid::new_v4(), group, user)),
        (
            "the deletion of a group with a member",
            format!("DELETE FROM user_groups WHERE id = '{group}'"),
        ),
        (
            "a second mode",
            "INSERT INTO user_group_grant_mode (id, mode) VALUES (2, 0)".to_owned(),
        ),
        (
            "an unknown mode",
            "INSERT INTO user_group_grant_mode (id, mode) VALUES (1, 2)".to_owned(),
        ),
    ] {
        let refused = h.ddl_conn.execute_unprepared(&sql).await;
        assert!(refused.is_err(), "{what} MUST be refused");
    }

    let manager = SchemaManager::new(&h.ddl_conn);
    let m0012 = Migrator::migrations().remove(11);
    assert_eq!(m0012.name(), "m0012_create_user_group_memberships");
    m0012.down(&manager).await.expect("down");
    for table in ["user_group_memberships", "user_group_grant_mode"] {
        let exists = manager.has_table(table).await.expect("probe");
        assert!(!exists, "{table} MUST be gone after the rollback");
    }

    m0012.up(&manager).await.expect("up again");
    let index = "idx_user_group_memberships_user";
    let has_index = manager.has_index("user_group_memberships", index).await;
    assert!(has_index.expect("probe"), "the index for a user is back");
    insert_membership(&h.provider, tenant, group, user).await;
    assert_eq!(stored_members(&h.provider, tenant).await, [user]);
    assert_eq!(modes.store_first(Required).await.expect("store"), Required);
}

//! Integration tests for `PendingDeprovisionRepoImpl` — the record of
//! unfinished user deletions — against a migrated in-memory `SQLite`. That
//! `record` really waits for another writer of the tenant is tested in
//! `user_group_membership_pg.rs`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use account_management::domain::error::DomainError;
use account_management::domain::user::pending_deprovision::PendingDeprovisionRepo;
use account_management::infra::storage::entity::user_group_write_state;
use account_management::infra::storage::repo_impl::PendingDeprovisionRepoImpl;
use sea_orm::EntityTrait;
use toolkit_db::secure::SecureEntityExt;
use toolkit_security::AccessScope;
use uuid::Uuid;

use common::*;

/// The store with an active root tenant and an active child.
async fn setup() -> (Harness, PendingDeprovisionRepoImpl, [Uuid; 2]) {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let (root, child) = (Uuid::new_v4(), Uuid::new_v4());
    seed_root(&harness, root).await;
    seed_active_child(&harness, child, root, "child", 1).await;
    let repo = PendingDeprovisionRepoImpl::new(Arc::clone(&harness.provider));
    (harness, repo, [root, child])
}

#[tokio::test]
async fn a_recorded_deletion_is_seen_until_cleared() {
    let (_harness, repo, [tenant, _]) = setup().await;
    let user = Uuid::new_v4();

    assert!(!repo.is_recorded(tenant, user).await.expect("read"));

    repo.record(tenant, user).await.expect("record");
    assert!(repo.is_recorded(tenant, user).await.expect("read"));

    repo.clear(tenant, user).await.expect("clear");
    assert!(!repo.is_recorded(tenant, user).await.expect("read"));
}

#[tokio::test]
async fn recording_and_clearing_are_idempotent() {
    // A retried DELETE records the same deletion again, and clears one
    // that a concurrent attempt already cleared.
    let (_harness, repo, [tenant, _]) = setup().await;
    let user = Uuid::new_v4();

    repo.record(tenant, user).await.expect("first record");
    repo.record(tenant, user)
        .await
        .expect("second record is a no-op");
    assert!(repo.is_recorded(tenant, user).await.expect("read"));

    repo.clear(tenant, user).await.expect("first clear");
    repo.clear(tenant, user)
        .await
        .expect("second clear is a no-op");
    assert!(!repo.is_recorded(tenant, user).await.expect("read"));
}

#[tokio::test]
async fn records_are_keyed_by_tenant_and_user() {
    // A deletion recorded for a user in one tenant says nothing about the
    // same user id in another tenant, nor about another user.
    let (_harness, repo, [tenant, other_tenant]) = setup().await;
    let (user, other_user) = (Uuid::new_v4(), Uuid::new_v4());

    repo.record(tenant, user).await.expect("record");

    assert!(!repo.is_recorded(other_tenant, user).await.expect("read"));
    assert!(!repo.is_recorded(tenant, other_user).await.expect("read"));

    repo.clear(other_tenant, user)
        .await
        .expect("clear other tenant");
    assert!(
        repo.is_recorded(tenant, user).await.expect("read"),
        "clearing another tenant's record leaves this one"
    );
}

/// How many write transactions of the tenant took its write row.
async fn write_revision(harness: &Harness, tenant: Uuid) -> i64 {
    let conn = harness.provider.conn().expect("conn");
    user_group_write_state::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant))
        .one(&conn)
        .await
        .expect("read the write row")
        .map_or(0, |row| row.revision)
}

/// An addition to a user group checks under the write row of the tenant that
/// no deletion of the user is recorded. The record must take the same row.
#[tokio::test]
async fn a_deletion_is_recorded_under_the_write_row_of_its_tenant() {
    let (harness, repo, [tenant, other_tenant]) = setup().await;

    for times in 1..=2 {
        repo.record(tenant, Uuid::new_v4()).await.expect("record");
        assert_eq!(write_revision(&harness, tenant).await, times);
    }

    assert_eq!(write_revision(&harness, other_tenant).await, 0);
}

/// The tenant can be suspended or deleted after `UserService` has checked it.
/// No deletion starts then, because nobody could finish it.
#[tokio::test]
async fn no_deletion_is_recorded_in_a_tenant_that_is_not_active() {
    let (harness, repo, [root, _]) = setup().await;
    let suspended = Uuid::new_v4();
    insert_tenant(
        &harness.provider,
        suspended,
        Some(root),
        "suspended",
        SUSPENDED,
        false,
        1,
    )
    .await
    .expect("seed a suspended tenant");
    let (unknown, user) = (Uuid::new_v4(), Uuid::new_v4());

    let suspended_err = repo.record(suspended, user).await.expect_err("suspended");
    let unknown_err = repo
        .record(unknown, user)
        .await
        .expect_err("no such tenant");

    assert!(
        matches!(suspended_err, DomainError::Validation { .. }),
        "{suspended_err:?}"
    );
    assert!(
        matches!(unknown_err, DomainError::NotFound { .. }),
        "{unknown_err:?}"
    );
    for tenant in [suspended, unknown] {
        assert!(!repo.is_recorded(tenant, user).await.expect("read"));
    }
}

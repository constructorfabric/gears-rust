//! Integration tests for `TenantHierarchyReadAdapter` (the tenant-resolver
//! plugin's read port) over a real `SQLite` database.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use account_management::domain::tenant::model::TenantStatus;
use account_management::domain::tenant::{StatusFilter, TenantHierarchyReadPort};
use account_management::infra::storage::repo_impl::TenantHierarchyReadAdapter;
use uuid::Uuid;

use common::*;

/// Exceed the `SQLite` limit of 32,766 bind parameters to force `get_bulk` to split the subtree.
const ABOVE_SQLITE_BIND_LIMIT: usize = 35_000;

/// Seed ids at both ends, in the middle and around the 30,000-id chunk boundary to
/// catch skipped chunks. Missing rows should be omitted.
#[tokio::test]
async fn get_bulk_hydrates_more_ids_than_one_statement_binds() {
    let h = setup_sqlite().await.expect("setup");
    let mut ids: Vec<Uuid> = (0..ABOVE_SQLITE_BIND_LIMIT)
        .map(|_| Uuid::new_v4())
        .collect();
    ids.sort_unstable();
    let seeded_at = [
        0,
        15_000,
        29_990,
        29_999,
        30_000,
        30_010,
        ABOVE_SQLITE_BIND_LIMIT - 1,
    ];
    let root = Uuid::new_v4();
    insert_tenant(&h.provider, root, None, "root", ACTIVE, false, 0)
        .await
        .unwrap();
    for at in seeded_at {
        insert_tenant(&h.provider, ids[at], Some(root), "t", ACTIVE, false, 1)
            .await
            .unwrap();
    }
    let adapter = TenantHierarchyReadAdapter::new(Arc::clone(&h.provider));

    // Reversed, to show the adapter does not rely on the caller's order.
    let mut requested = ids.clone();
    requested.reverse();
    let rows = adapter
        .get_bulk(&requested, &StatusFilter::VisibleAll)
        .await
        .expect("get_bulk must not exceed the bind-parameter limit");
    let mut got: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    got.sort_unstable();
    let expected: Vec<Uuid> = seeded_at.iter().map(|at| ids[*at]).collect();
    assert_eq!(got, expected);

    // The status filter binds parameters too, and applies to every chunk.
    let rows = adapter
        .get_bulk(
            &requested,
            &StatusFilter::VisibleIn(vec![TenantStatus::Active, TenantStatus::Suspended]),
        )
        .await
        .expect("get_bulk with a status filter");
    assert_eq!(rows.len(), seeded_at.len());
    let rows = adapter
        .get_bulk(
            &requested,
            &StatusFilter::VisibleIn(vec![TenantStatus::Deleted]),
        )
        .await
        .expect("get_bulk with a status filter");
    assert!(rows.is_empty());
}

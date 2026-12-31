//! Integration tests for `TenantHierarchyReadAdapter` (the tenant-resolver
//! plugin's read port) over a real `SQLite` database.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use account_management::domain::error::DomainError;
use account_management::domain::tenant::model::TenantStatus;
use account_management::domain::tenant::{BarrierMode, StatusFilter, TenantHierarchyReadPort};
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
    let adapter = TenantHierarchyReadAdapter::new(h.provider.db());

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

async fn chain(
    h: &Harness,
    id: Uuid,
    mode: BarrierMode,
) -> Result<Option<(Uuid, Vec<Uuid>)>, DomainError> {
    let chain = TenantHierarchyReadAdapter::new(h.provider.db())
        .get_ancestors(id, mode)
        .await?;
    Ok(chain.map(|c| {
        (
            c.tenant.id,
            sorted(c.ancestors.iter().map(|t| t.id).collect()),
        )
    }))
}

#[tokio::test]
async fn get_ancestors_returns_the_tenant_and_its_chain() {
    let h = setup_sqlite().await.expect("setup");
    let t = BarrierTopology::new();
    seed_barrier_topology(&h.provider, &t).await.expect("seed");

    for (id, respect, ignore) in [
        (t.root, vec![], vec![]),
        (t.xc, vec![t.root, t.x], vec![t.root, t.x]),
        // A self-managed tenant sees nobody above it.
        (t.y, vec![], vec![t.root, t.x]),
        // The nearest self-managed ancestor is the last one visible.
        (t.yc, vec![t.y], vec![t.root, t.x, t.y]),
    ] {
        let got = chain(&h, id, BarrierMode::Respect).await.expect("respect");
        assert_eq!(got, Some((id, sorted(respect))), "respect, {id}");
        let got = chain(&h, id, BarrierMode::Ignore).await.expect("ignore");
        assert_eq!(got, Some((id, sorted(ignore))), "ignore, {id}");
    }
}

#[tokio::test]
async fn get_ancestors_hides_absent_and_provisioning_tenants() {
    let h = setup_sqlite().await.expect("setup");
    let root = Uuid::new_v4();
    insert_tenant(&h.provider, root, None, "root", ACTIVE, false, 0)
        .await
        .unwrap();
    insert_closure(&h.provider, root, root, 0, ACTIVE)
        .await
        .unwrap();
    let provisioning = Uuid::new_v4();
    insert_tenant(
        &h.provider,
        provisioning,
        Some(root),
        "new",
        PROVISIONING,
        false,
        1,
    )
    .await
    .unwrap();

    for id in [Uuid::new_v4(), provisioning] {
        let got = chain(&h, id, BarrierMode::Ignore).await.expect("read");
        assert_eq!(got, None);
    }
}

/// A shorter chain would hide a policy of an ancestor, so a broken closure
/// is an error.
#[tokio::test]
async fn get_ancestors_fails_on_a_broken_closure() {
    let h = setup_sqlite().await.expect("setup");
    let (parent, child, no_self_row) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for (id, above, status, depth) in [
        (parent, None, PROVISIONING, 0),
        (child, Some(parent), ACTIVE, 1),
        (no_self_row, Some(parent), ACTIVE, 1),
    ] {
        insert_tenant(&h.provider, id, above, "t", status, false, depth)
            .await
            .unwrap();
    }
    insert_closure(&h.provider, child, child, 0, ACTIVE)
        .await
        .unwrap();
    insert_closure(&h.provider, parent, child, 0, ACTIVE)
        .await
        .unwrap();

    for id in [child, no_self_row] {
        let got = chain(&h, id, BarrierMode::Respect).await;
        assert!(matches!(got, Err(DomainError::Internal { .. })), "{got:?}");
    }
}

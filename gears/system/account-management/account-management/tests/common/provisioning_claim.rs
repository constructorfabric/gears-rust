//! What `TenantRepo::claim_provisioning` does on every database. Run by the
//! `SQLite` and by the Postgres suite.

use account_management::domain::error::DomainError;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::tenant::closure::build_activation_rows;
use account_management::domain::tenant::model::{NewTenant, TenantStatus};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    Harness, allow_all, fetch_tenant, insert_provisioning_tenant, seed_active_child, seed_root,
};

/// Only a free `Provisioning` row can be claimed, and only once. A claim of
/// another worker counts at any age: only the reaper takes an old one over.
pub async fn assert_only_a_free_provisioning_row_is_claimed(h: &Harness) {
    let now = OffsetDateTime::now_utc();
    let [root, free, held, parked, active, missing] = std::array::from_fn(|_| Uuid::new_v4());
    let (worker, reaper) = (Uuid::new_v4(), Uuid::new_v4());
    seed_root(h, root).await;
    seed_active_child(h, active, root, "active", 1).await;
    for (id, claimed_by, parked_at) in [
        (free, None, None),
        (held, Some(reaper), None),
        (parked, None, Some(now)),
    ] {
        let claimed_at = claimed_by.map(|_| now - Duration::hours(1));
        let name = id.to_string();
        insert_provisioning_tenant(
            &h.provider,
            id,
            Some(root),
            &name,
            1,
            now,
            claimed_by,
            claimed_at,
            parked_at,
        )
        .await
        .expect("seed");
    }

    let mut claimed = Vec::new();
    for id in [free, held, parked, active, missing, free] {
        let claim = h
            .repo
            .claim_provisioning(&allow_all(), id, worker, now)
            .await;
        claimed.push(claim.expect("claim"));
    }

    assert_eq!(claimed, [true, false, false, false, false, false]);
    for (id, holder) in [
        (free, Some(worker)),
        (held, Some(reaper)),
        (parked, None),
        (active, None),
    ] {
        let row = fetch_tenant(&h.provider, id).await.expect("fetch");
        let row = row.expect("row");
        assert_eq!(row.claimed_by, holder);
        assert_eq!(row.claimed_at.is_some(), holder.is_some());
    }
}

/// The `created_at` that an insert returns is the stored one, and a tenant that
/// is created again with the same id has another. A saga knows its own row by it.
pub async fn assert_created_at_tells_the_row(h: &Harness) {
    let (root, child) = (Uuid::new_v4(), Uuid::new_v4());
    seed_root(h, root).await;
    let scope = allow_all();
    let new = NewTenant {
        id: child,
        parent_id: Some(root),
        name: "child".to_owned(),
        self_managed: false,
        tenant_type_uuid: Uuid::nil(),
        depth: 1,
    };

    let first = h.repo.insert_provisioning(&scope, &new).await;
    let first = first.expect("insert").created_at;
    let stored = h.repo.find_by_id(&scope, child).await.expect("read");
    assert_eq!(stored.expect("row").created_at, first);

    let removed = h.repo.compensate_provisioning(&scope, child, None).await;
    removed.expect("remove");
    let again = h.repo.insert_provisioning(&scope, &new).await;
    assert_ne!(again.expect("insert").created_at, first);
}

/// The claim and the activation exclude each other, until the claim is
/// released.
pub async fn assert_a_claimed_row_is_not_activated(h: &Harness) {
    let now = OffsetDateTime::now_utc();
    let (root, child, worker) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    seed_root(h, root).await;
    insert_provisioning_tenant(
        &h.provider,
        child,
        Some(root),
        "child",
        1,
        now,
        None,
        None,
        None,
    )
    .await
    .expect("seed");
    let scope = allow_all();
    let ancestors = h
        .repo
        .load_ancestor_chain_through_parent(&scope, root)
        .await
        .expect("ancestors");
    let closure = build_activation_rows(child, TenantStatus::Active, false, &ancestors);
    let activate = || h.repo.activate_tenant(&scope, child, &closure, None);

    let claimed = h.repo.claim_provisioning(&scope, child, worker, now).await;
    assert!(claimed.expect("claim"));
    let refused = activate().await;
    assert!(
        matches!(refused, Err(DomainError::Conflict { .. })),
        "got {refused:?}"
    );

    let released = h.repo.clear_retention_claim(&scope, child, worker).await;
    released.expect("release");
    let row = activate().await.expect("activate");
    assert_eq!(row.status, TenantStatus::Active);
}

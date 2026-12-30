//! What `TenantRepo::claim_provisioning` and `put_back_provisioning` do on every
//! database. Run by the `SQLite` and by the Postgres suite.

use account_management::domain::error::DomainError;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::tenant::closure::build_activation_rows;
use account_management::domain::tenant::model::{NewTenant, TenantModel, TenantStatus};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    Harness, allow_all, fetch_tenant, insert_provisioning_tenant, seed_active_child, seed_root,
};

/// Only a free `Provisioning` row can be claimed, and only once. A claim of
/// another worker counts until it is 10 minutes old, as it does for the reaper.
/// The worker of an older one is taken for gone.
pub async fn assert_only_a_free_provisioning_row_is_claimed(h: &Harness) {
    let now = OffsetDateTime::now_utc();
    let [root, free, held, left, parked, active, missing] = std::array::from_fn(|_| Uuid::new_v4());
    let (worker, reaper) = (Uuid::new_v4(), Uuid::new_v4());
    seed_root(h, root).await;
    seed_active_child(h, active, root, "active", 1).await;
    for (id, claim_age, parked_at) in [
        (free, None, None),
        (held, Some(9), None),
        (left, Some(11), None),
        (parked, None, Some(now)),
    ] {
        let claimed_by = claim_age.map(|_| reaper);
        let claimed_at = claim_age.map(|minutes| now - Duration::minutes(minutes));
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
    for id in [free, held, left, parked, active, missing, free, left] {
        let created_at = match fetch_tenant(&h.provider, id).await.expect("fetch") {
            Some(row) => row.created_at,
            None => now,
        };
        let claim = h
            .repo
            .claim_provisioning(&allow_all(), id, created_at, worker, now)
            .await;
        claimed.push(claim.expect("claim"));
    }

    assert_eq!(
        claimed,
        [true, false, true, false, false, false, false, false]
    );
    for (id, holder) in [
        (free, Some(worker)),
        (held, Some(reaper)),
        (left, Some(worker)),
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
    let again = again.expect("insert").created_at;
    assert_ne!(again, first);

    let (worker, now) = (Uuid::new_v4(), OffsetDateTime::now_utc());
    let mut claimed = Vec::new();
    for created_at in [first, again] {
        let claim = h
            .repo
            .claim_provisioning(&scope, child, created_at, worker, now)
            .await;
        claimed.push(claim.expect("claim"));
    }
    assert_eq!(claimed, [false, true]);
}

/// A child under a parent of its own, and the row that its insert has returned.
/// The row is an hour old.
async fn insert_child(h: &Harness) -> (NewTenant, TenantModel) {
    let [root, parent, child] = std::array::from_fn(|_| Uuid::new_v4());
    seed_root(h, root).await;
    seed_active_child(h, parent, root, "parent", 1).await;
    let new = NewTenant {
        id: child,
        parent_id: Some(parent),
        name: "child".to_owned(),
        self_managed: true,
        tenant_type_uuid: Uuid::new_v4(),
        depth: 2,
    };
    let row = h.repo.insert_provisioning(&allow_all(), &new).await;
    let mut row = row.expect("insert");
    row.created_at -= Duration::hours(1);
    (new, row)
}

async fn put_back(h: &Harness, row: &TenantModel, realm: &Value, worker: Uuid) -> bool {
    let now = OffsetDateTime::now_utc();
    let stored = h
        .repo
        .put_back_provisioning(&allow_all(), row, Some(realm), worker, now)
        .await;
    stored.expect("put back")
}

/// The reaper has removed the row and a saga puts it back as it was, with the
/// metadata. A parent that is deleted meanwhile is no reason to keep the `IdP`
/// part.
pub async fn assert_a_removed_row_is_put_back(h: &Harness) {
    let (scope, realm) = (allow_all(), json!({ "realm": "late" }));
    let (_, row) = insert_child(h).await;
    let (child, parent) = (row.id, row.parent_id.expect("parent"));
    let removed = h.repo.compensate_provisioning(&scope, child, None).await;
    removed.expect("remove");
    // The saga can have written the metadata after that. Only SQLite takes it.
    h.repo.upsert_idp_metadata(&scope, child, None).await.ok();
    let now = OffsetDateTime::now_utc();
    let deleted = h
        .repo
        .schedule_deletion(&scope, parent, Uuid::nil(), now, None)
        .await;
    deleted.expect("delete the parent");

    assert!(put_back(h, &row, &realm, Uuid::new_v4()).await);
    let restored = fetch_tenant(&h.provider, child).await.unwrap().unwrap();
    let parent = fetch_tenant(&h.provider, parent).await.unwrap().unwrap();
    assert_eq!(restored.path, format!("{}/{child}", parent.path));

    let stored = h.repo.find_by_id(&scope, child).await.expect("read");
    let mut stored = stored.expect("row");
    stored.updated_at = row.updated_at;
    assert_eq!(stored, row);
    let metadata = h.repo.find_idp_metadata(&scope, child).await;
    assert_eq!(metadata.expect("metadata"), Some(realm));
}

/// The saga holds the row that it has put back: neither another request nor the
/// reaper gets the id. When the saga lets go of it, the reaper finds the row.
pub async fn assert_a_row_put_back_is_held(h: &Harness) {
    let (scope, saga) = (allow_all(), Uuid::new_v4());
    let (new, row) = insert_child(h).await;
    // Nothing is written while the id has a row.
    assert!(!put_back(h, &row, &Value::Null, saga).await);
    let kept = fetch_tenant(&h.provider, row.id).await.expect("fetch");
    assert_eq!(kept.expect("row").claimed_by, None);
    let removed = h.repo.compensate_provisioning(&scope, row.id, None).await;
    removed.expect("remove");

    assert!(put_back(h, &row, &Value::Null, saga).await);

    let taken = h.repo.insert_provisioning(&scope, &new).await;
    taken.expect_err("the id is taken");
    let now = OffsetDateTime::now_utc();
    let old = now - Duration::minutes(5);
    let stuck = || h.repo.scan_stuck_provisioning(&scope, now, old, 10);
    assert!(stuck().await.expect("scan").is_empty());
    let released = h.repo.clear_retention_claim(&scope, row.id, saga).await;
    released.expect("release");
    let found: Vec<_> = stuck().await.expect("scan");
    assert_eq!(found.iter().map(|r| r.id).collect::<Vec<_>>(), [row.id]);
}

/// Without a parent, or with another root in its place, there is nowhere to put
/// a row back.
pub async fn assert_a_row_without_a_place_is_not_put_back(h: &Harness) {
    let now = OffsetDateTime::now_utc();
    let root = Uuid::new_v4();
    seed_root(h, root).await;
    let scope = allow_all();
    let root = h.repo.find_by_id(&scope, root).await.expect("read");
    let root = root.expect("root");
    let another_root = TenantModel {
        id: Uuid::new_v4(),
        ..root.clone()
    };
    let orphan = TenantModel {
        id: Uuid::new_v4(),
        parent_id: Some(Uuid::new_v4()),
        depth: 1,
        ..root
    };

    for row in [another_root, orphan] {
        let stored = h
            .repo
            .put_back_provisioning(&scope, &row, None, Uuid::new_v4(), now)
            .await;
        assert!(!stored.expect("put back"));
        let found = fetch_tenant(&h.provider, row.id).await.expect("fetch");
        assert!(found.is_none());
    }
}

/// The claim and the activation exclude each other, until the claim is
/// released. A request that knows the id, but not this row, does not activate it.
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
    let activate = |created_at| {
        let (repo, scope, closure) = (&h.repo, &scope, &closure);
        async move {
            repo.activate_tenant(scope, child, created_at, closure, None)
                .await
        }
    };

    let claimed = h
        .repo
        .claim_provisioning(&scope, child, now, worker, now)
        .await;
    assert!(claimed.expect("claim"));
    let refused = activate(now).await;
    assert!(
        matches!(refused, Err(DomainError::Conflict { .. })),
        "got {refused:?}"
    );

    let released = h.repo.clear_retention_claim(&scope, child, worker).await;
    released.expect("release");
    let missed = activate(now - Duration::seconds(1)).await;
    assert!(
        matches!(missed, Err(DomainError::NotFound { .. })),
        "got {missed:?}"
    );
    let row = activate(now).await.expect("activate");
    assert_eq!(row.status, TenantStatus::Active);
}

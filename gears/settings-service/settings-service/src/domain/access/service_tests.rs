//! Set, clear, read and list over the resolution harness.

use std::sync::Arc;
use toolkit_db::TxConfig;

use serde_json::json;
use settings_service_sdk::SettingKey;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{AccessActor, AccessReadout, AccessService};
use crate::domain::access::{ABSENT_RESTRICTION_TAG, TenantAccess};
use crate::domain::category::DomainVisibility;
use crate::domain::error::DomainError;
use crate::domain::resolution::{ScopeTarget, scope_class};
use crate::infra::storage::access_repo::AccessRepo;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::test_support::{FixedScope, RecordingAudit, ResolutionHarness};

type Service = AccessService<DeclarationRepo, AccessRepo, Arc<RecordingAudit>>;

struct Harness {
    base: ResolutionHarness,
    service: Service,
    audit: Arc<RecordingAudit>,
}

impl Harness {
    async fn new() -> Self {
        let base = ResolutionHarness::new().await;
        let audit = Arc::new(RecordingAudit::default());
        let service = AccessService::new(
            DeclarationRepo,
            AccessRepo,
            Arc::clone(&audit),
            Arc::clone(&base.hierarchy) as Arc<dyn crate::domain::resolution::TenantHierarchy>,
            Arc::new(FixedScope(base.tree.root)),
            Arc::clone(&base.cache),
        );
        Self {
            base,
            service,
            audit,
        }
    }

    fn key(&self, name: &str) -> SettingKey {
        self.base.key(name)
    }

    /// Resolve the chains, then store the restriction — the two steps the
    /// REST handler takes around its transaction, here over one runner.
    async fn set<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        actor: &AccessActor,
        key: &SettingKey,
        target: Uuid,
        access: TenantAccess,
        if_match: Option<&str>,
    ) -> Result<AccessReadout, DomainError> {
        let chains = self
            .service
            .authorized_hierarchy_chains(actor, target)
            .await?;
        self.service
            .set(conn, actor, &chains, key, target, access, if_match)
            .await
    }

    /// Resolve the chains, then clear the restriction; as [`Self::set`].
    async fn clear<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        actor: &AccessActor,
        key: &SettingKey,
        target: Uuid,
        if_match: Option<&str>,
    ) -> Result<AccessReadout, DomainError> {
        let chains = self
            .service
            .authorized_hierarchy_chains(actor, target)
            .await?;
        self.service
            .clear(conn, actor, &chains, key, target, if_match)
            .await
    }
}

fn actor(tenant: Uuid) -> AccessActor {
    AccessActor {
        ctx: SecurityContext::builder()
            .subject_id(Uuid::new_v4())
            .subject_tenant_id(tenant)
            .build()
            .expect("context"),
        request_id: "req".to_owned(),
        visibility: crate::domain::category::DomainVisibility::Unrestricted,
    }
}

#[tokio::test]
async fn set_read_and_clear_round_trip_with_their_tags_and_records() {
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let root = actor(t.root);

    let fresh = h
        .service
        .read(&conn, &root, &h.key("strict"), t.b)
        .await
        .expect("reads");
    assert!(fresh.stored.is_none());
    assert_eq!(fresh.effective.access, TenantAccess::Overridable);
    assert_eq!(fresh.etag.as_str(), ABSENT_RESTRICTION_TAG);

    let set = h
        .set(
            &conn,
            &root,
            &h.key("strict"),
            t.a,
            TenantAccess::Hidden,
            Some(ABSENT_RESTRICTION_TAG),
        )
        .await
        .expect("sets");
    assert_eq!(
        set.stored.as_ref().map(|r| r.access),
        Some(TenantAccess::Hidden)
    );
    assert_ne!(set.etag.as_str(), ABSENT_RESTRICTION_TAG);

    // The descendant reads as hidden, supplied by its ancestor; it has no row.
    let below = h
        .service
        .read(&conn, &root, &h.key("strict"), t.b)
        .await
        .expect("reads");
    assert!(below.stored.is_none());
    assert_eq!(below.effective.access, TenantAccess::Hidden);
    assert_eq!(below.effective.supplied_by, Some(t.a));

    // A stale or missing tag stores nothing.
    assert!(matches!(
        h.set(
            &conn,
            &root,
            &h.key("strict"),
            t.a,
            TenantAccess::ReadOnly,
            Some(ABSENT_RESTRICTION_TAG)
        )
        .await,
        Err(DomainError::PreconditionFailed { .. })
    ));
    assert!(matches!(
        h.set(
            &conn,
            &root,
            &h.key("strict"),
            t.a,
            TenantAccess::ReadOnly,
            None
        )
        .await,
        Err(DomainError::PreconditionRequired { .. })
    ));

    let cleared = h
        .clear(&conn, &root, &h.key("strict"), t.a, Some(set.etag.as_str()))
        .await
        .expect("clears");
    assert!(cleared.stored.is_none());
    assert_eq!(cleared.effective.access, TenantAccess::Overridable);
    assert_eq!(cleared.etag.as_str(), ABSENT_RESTRICTION_TAG);
    // Clearing again is a no-op that still needs the absent-state tag.
    assert!(
        h.clear(
            &conn,
            &root,
            &h.key("strict"),
            t.a,
            Some(ABSENT_RESTRICTION_TAG)
        )
        .await
        .is_ok()
    );
    assert_eq!(h.audit.operations(), vec!["create", "remove"]);
}

#[tokio::test]
async fn a_restrictions_audit_images_carry_the_pair_and_its_access_not_the_setter() {
    // Who changed a restriction is the record's actor, which the history read
    // classifies and masks. Repeating the setter inside the images would put
    // the same identity beside that mask in the clear, so the images describe
    // the row alone.
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let root = actor(t.root);
    let key = h.key("strict");

    let set = h
        .set(
            &conn,
            &root,
            &key,
            t.a,
            TenantAccess::Hidden,
            Some(ABSENT_RESTRICTION_TAG),
        )
        .await
        .expect("sets");
    let changed = h
        .set(
            &conn,
            &root,
            &key,
            t.a,
            TenantAccess::ReadOnly,
            Some(set.etag.as_str()),
        )
        .await
        .expect("changes");
    h.clear(&conn, &root, &key, t.a, Some(changed.etag.as_str()))
        .await
        .expect("clears");

    let records = h.audit.records();
    assert_eq!(records.len(), 3, "{records:?}");
    for record in &records {
        assert_eq!(record.actor, root.ctx.subject_id().to_string());
        for image in [&record.pre_image, &record.post_image]
            .into_iter()
            .flatten()
        {
            let crate::audit::AuditValue::Clear(image) = image else {
                panic!("a restriction is never secret: {record:?}");
            };
            assert_eq!(image["tenant_id"], json!(t.a), "{image}");
            assert!(image["access"].is_string(), "{image}");
            assert!(image.get("set_by").is_none(), "no setter in {image}");
        }
    }
}

#[tokio::test]
async fn a_declaration_outside_the_callers_domain_is_absent_to_every_permission_operation() {
    // The read of the setting answers 404 for a declaration outside the
    // caller's administrative domain; its permissions must not answer
    // anything else, or they would show what the read hides and let a
    // restriction be placed on it.
    let h = Harness::new().await;
    let id = h
        .base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    h.base.bind_domain(id, "infrastructure").await;
    h.base
        .declare("open", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let key = h.key("strict");
    let within = |domain: &str| AccessActor {
        visibility: DomainVisibility::Restricted(vec![domain.to_owned()]),
        ..actor(t.root)
    };
    let outside = within("commercial");

    let absent = |result: Result<(), DomainError>, what: &str| {
        assert_eq!(
            result,
            Err(DomainError::NotFound {
                resource: "declaration"
            }),
            "{what}"
        );
    };
    absent(
        h.service.read(&conn, &outside, &key, t.a).await.map(drop),
        "read",
    );
    absent(
        h.set(
            &conn,
            &outside,
            &key,
            t.a,
            TenantAccess::Hidden,
            Some(ABSENT_RESTRICTION_TAG),
        )
        .await
        .map(drop),
        "set",
    );
    absent(
        h.clear(&conn, &outside, &key, t.a, Some(ABSENT_RESTRICTION_TAG))
            .await
            .map(drop),
        "clear",
    );
    absent(
        h.service.list(&conn, &outside, &key).await.map(drop),
        "list",
    );
    assert!(h.audit.records().is_empty(), "nothing was written");

    // Inside the domain it is there, and an undomained declaration is there
    // for every restricted caller.
    let inside = within("infrastructure");
    h.set(
        &conn,
        &inside,
        &key,
        t.a,
        TenantAccess::Hidden,
        Some(ABSENT_RESTRICTION_TAG),
    )
    .await
    .expect("inside the domain");
    h.service
        .read(&conn, &outside, &h.key("open"), t.a)
        .await
        .expect("an undomained declaration");
}

#[tokio::test]
async fn a_retired_declaration_keeps_its_restrictions_readable_but_takes_no_new_change() {
    // A restriction is a change to a live setting, as a value write is: a
    // retired declaration refuses both as retired. The rows it keeps across a
    // retire stay readable, which is what a revive brings back.
    let h = Harness::new().await;
    let id = h
        .base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let root = actor(t.root);
    let key = h.key("strict");
    let set = h
        .set(
            &conn,
            &root,
            &key,
            t.a,
            TenantAccess::Hidden,
            Some(ABSENT_RESTRICTION_TAG),
        )
        .await
        .expect("sets");
    h.base.retire(id).await;

    let read = h
        .service
        .read(&conn, &root, &key, t.a)
        .await
        .expect("reads a retired declaration's row");
    assert_eq!(read.stored.map(|r| r.access), Some(TenantAccess::Hidden));
    assert_eq!(
        h.service
            .list(&conn, &root, &key)
            .await
            .expect("lists")
            .rows
            .len(),
        1
    );
    let retired = |result: Result<crate::domain::access::AccessReadout, DomainError>,
                   what: &str| {
        assert!(
            matches!(result, Err(DomainError::Retired { .. })),
            "{what}: {result:?}"
        );
    };
    retired(
        h.set(
            &conn,
            &root,
            &key,
            t.a,
            TenantAccess::ReadOnly,
            Some(set.etag.as_str()),
        )
        .await,
        "set",
    );
    retired(
        h.clear(&conn, &root, &key, t.a, Some(set.etag.as_str()))
            .await,
        "clear",
    );
    assert_eq!(
        h.audit.operations(),
        vec!["create"],
        "nothing further written"
    );
}

#[tokio::test]
async fn only_a_reachable_strict_descendant_can_be_restricted_and_overridable_is_not_a_value() {
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    for (caller, target) in [(t.a, t.a), (t.b, t.a), (t.a, t.c), (t.a, t.s)] {
        assert!(
            matches!(
                h.set(
                    &conn,
                    &actor(caller),
                    &h.key("strict"),
                    target,
                    TenantAccess::ReadOnly,
                    Some(ABSENT_RESTRICTION_TAG)
                )
                .await,
                Err(DomainError::Unauthorized { .. })
            ),
            "{caller} -> {target}"
        );
    }
    assert!(matches!(
        h.set(
            &conn,
            &actor(t.root),
            &h.key("strict"),
            t.a,
            TenantAccess::Overridable,
            Some(ABSENT_RESTRICTION_TAG)
        )
        .await,
        Err(DomainError::Validation { .. })
    ));
    assert!(matches!(
        h.service
            .read(&conn, &actor(t.root), &h.key("ghost"), t.a)
            .await,
        Err(DomainError::NotFound { .. })
    ));
}

#[tokio::test]
async fn a_hidden_caller_sees_nothing_and_a_restriction_evicts_the_subtree() {
    let h = Harness::new().await;
    let d = h
        .base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    h.base.set(d, t.root, json!(true)).await;
    for tenant in [t.a, t.b, t.c] {
        h.base
            .resolve("strict", ScopeTarget::Tenant(tenant))
            .await
            .expect("cached");
    }

    h.set(
        &conn,
        &actor(t.root),
        &h.key("strict"),
        t.a,
        TenantAccess::Hidden,
        Some(ABSENT_RESTRICTION_TAG),
    )
    .await
    .expect("sets");
    h.service
        .evict(&h.key("strict"), t.a)
        .await
        .expect("evicts");
    let key = h.key("strict");
    assert!(
        h.base.cache.get(key.as_str(), t.a).is_none()
            && h.base.cache.get(key.as_str(), t.b).is_none()
    );
    assert!(
        h.base.cache.get(key.as_str(), t.c).is_some(),
        "the sibling branch keeps its entry"
    );

    // The hidden tenant cannot even read its own access: absent, not forbidden.
    assert!(matches!(
        h.service
            .read(&conn, &actor(t.b), &h.key("strict"), t.b)
            .await,
        Err(DomainError::NotFound { .. })
    ));
    // Its value still resolves: access gates the caller, not the value.
    assert_eq!(
        h.base
            .resolve("strict", ScopeTarget::Tenant(t.b))
            .await
            .expect("resolves")
            .value,
        json!(true)
    );
}

#[tokio::test]
async fn the_list_covers_the_callers_subtree_without_standalone_branches() {
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let root = actor(t.root);
    for tenant in [t.a, t.b, t.c] {
        h.set(
            &conn,
            &root,
            &h.key("strict"),
            tenant,
            TenantAccess::ReadOnly,
            Some(ABSENT_RESTRICTION_TAG),
        )
        .await
        .expect("sets");
    }
    // `s` is standalone: root cannot restrict it, so no row can exist for it.
    let all: Vec<Uuid> = h
        .service
        .list(&conn, &root, &h.key("strict"))
        .await
        .expect("lists")
        .rows
        .into_iter()
        .map(|r| r.tenant_id)
        .collect();
    assert_eq!(all.len(), 3);
    assert!(all.contains(&t.a) && all.contains(&t.b) && all.contains(&t.c));

    // `a` sees its own row and `b`'s, not the sibling `c`'s.
    let from_a: Vec<Uuid> = h
        .service
        .list(&conn, &actor(t.a), &h.key("strict"))
        .await
        .expect("lists")
        .rows
        .into_iter()
        .map(|r| r.tenant_id)
        .collect();
    assert_eq!(from_a.len(), 2);
    assert!(from_a.contains(&t.a) && from_a.contains(&t.b));
}

#[tokio::test]
async fn a_row_below_a_hidden_tenant_is_stored_and_takes_effect_when_the_ancestor_lifts() {
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let root = actor(t.root);

    // `a` is hidden, and `b` below it is recorded `read_only` anyway. The
    // stricter ancestor dominates, so `b` reads `hidden` and its own row waits.
    h.set(
        &conn,
        &root,
        &h.key("strict"),
        t.a,
        TenantAccess::Hidden,
        Some(ABSENT_RESTRICTION_TAG),
    )
    .await
    .expect("the ancestor");
    let below = h
        .set(
            &conn,
            &root,
            &h.key("strict"),
            t.b,
            TenantAccess::ReadOnly,
            Some(ABSENT_RESTRICTION_TAG),
        )
        .await
        .expect("stored under a stricter ancestor");
    assert_eq!(
        below.stored.as_ref().map(|r| r.access),
        Some(TenantAccess::ReadOnly),
        "the row is stored even while dominated"
    );
    assert_eq!(below.effective.access, TenantAccess::Hidden);
    assert_eq!(below.effective.supplied_by, Some(t.a));

    // Lifting the ancestor's restriction is what makes the waiting row the
    // answer: nothing about `b`'s row changed, only what dominates it.
    let ancestor = h
        .service
        .read(&conn, &root, &h.key("strict"), t.a)
        .await
        .expect("reads");
    h.clear(
        &conn,
        &root,
        &h.key("strict"),
        t.a,
        Some(ancestor.etag.as_str()),
    )
    .await
    .expect("cleared");
    let now = h
        .service
        .read(&conn, &root, &h.key("strict"), t.b)
        .await
        .expect("reads");
    assert_eq!(now.effective.access, TenantAccess::ReadOnly);
    assert_eq!(now.effective.supplied_by, Some(t.b));
}

#[tokio::test]
async fn clearing_removes_one_row_and_leaves_an_ancestor_s_in_force() {
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let root = actor(t.root);

    // Two rows on one chain: `a` read-only, `b` hidden.
    h.set(
        &conn,
        &root,
        &h.key("strict"),
        t.a,
        TenantAccess::ReadOnly,
        Some(ABSENT_RESTRICTION_TAG),
    )
    .await
    .expect("the ancestor");
    let deeper = h
        .set(
            &conn,
            &root,
            &h.key("strict"),
            t.b,
            TenantAccess::Hidden,
            Some(ABSENT_RESTRICTION_TAG),
        )
        .await
        .expect("the descendant");

    // Clearing `b`'s row removes that row only; what `a` imposes still reaches
    // `b`, so the pair falls back to the ancestor rather than to overridable.
    let cleared = h
        .clear(
            &conn,
            &root,
            &h.key("strict"),
            t.b,
            Some(deeper.etag.as_str()),
        )
        .await
        .expect("cleared");
    assert!(cleared.stored.is_none());
    assert_eq!(cleared.etag.as_str(), ABSENT_RESTRICTION_TAG);
    assert_eq!(cleared.effective.access, TenantAccess::ReadOnly);
    assert_eq!(cleared.effective.supplied_by, Some(t.a));

    // And `a`'s own row is untouched: one row was cleared, not the chain.
    let ancestor = h
        .service
        .read(&conn, &root, &h.key("strict"), t.a)
        .await
        .expect("reads");
    assert_eq!(
        ancestor.stored.as_ref().map(|r| r.access),
        Some(TenantAccess::ReadOnly)
    );

    // Clearing the last row leaves the pair overridable everywhere.
    h.clear(
        &conn,
        &root,
        &h.key("strict"),
        t.a,
        Some(ancestor.etag.as_str()),
    )
    .await
    .expect("cleared");
    let free = h
        .service
        .read(&conn, &root, &h.key("strict"), t.b)
        .await
        .expect("reads");
    assert_eq!(free.effective.access, TenantAccess::Overridable);
    assert!(free.effective.supplied_by.is_none());
}

/// Chains resolved for one caller and target cannot be spent on another pair:
/// the mutation refuses them before touching storage.
#[tokio::test]
async fn chains_resolved_for_another_pair_are_refused_and_store_nothing() {
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let root = actor(t.root);
    let key = h.key("strict");
    let for_a = h
        .service
        .authorized_hierarchy_chains(&root, t.a)
        .await
        .expect("resolves");

    // Another target than the chains were resolved for.
    assert!(matches!(
        h.service
            .set(
                &conn,
                &root,
                &for_a,
                &key,
                t.b,
                TenantAccess::ReadOnly,
                Some(ABSENT_RESTRICTION_TAG),
            )
            .await,
        Err(DomainError::Internal { .. })
    ));
    // Another caller than the chains were resolved for.
    assert!(matches!(
        h.service
            .clear(
                &conn,
                &actor(t.a),
                &for_a,
                &key,
                t.a,
                Some(ABSENT_RESTRICTION_TAG),
            )
            .await,
        Err(DomainError::Internal { .. })
    ));
    let read = h
        .service
        .read(&conn, &root, &key, t.b)
        .await
        .expect("reads");
    assert!(read.stored.is_none());
    assert!(h.audit.operations().is_empty());
}

/// Why the chains are resolved before the transaction: with the guard the
/// database-backed tenant resolver trips installed, a hierarchy lookup from
/// inside an open transaction fails as unavailable, while the same lookup
/// outside it succeeds.
#[tokio::test]
async fn a_hierarchy_lookup_inside_a_transaction_is_refused_by_the_connection_guard() {
    use crate::domain::resolution::TenantHierarchy;

    let h = Harness::new().await;
    let t = &h.base.tree;
    *h.base.hierarchy.connection_guard.lock().expect("lock") = Some(Arc::clone(&h.base.db));
    let tenant = t.a;

    let hierarchy = Arc::clone(&h.base.hierarchy);
    let inside: Result<Vec<Uuid>, DomainError> = h
        .base
        .db
        .db()
        .transaction(TxConfig::read_write(), async |_tx| {
            hierarchy.chain(tenant).await
        })
        .await;
    assert!(
        matches!(inside, Err(DomainError::Unavailable { .. })),
        "{inside:?}"
    );

    let outside = h.base.hierarchy.chain(tenant).await.expect("resolves");
    assert_eq!(outside.last(), Some(&tenant));
}

#[tokio::test]
async fn a_restriction_set_and_a_clear_each_evict_the_descendants_cached_value() {
    // What the REST handler does around its transaction: the change, then the
    // local eviction. That neither reaches the broker is pinned where a broker
    // is wired — the replica suite drives both routes over a recording one.
    let h = Harness::new().await;
    let d = h
        .base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    h.base.set(d, t.root, json!(true)).await;
    let key = h.key("strict");
    let warm = || async {
        h.base
            .resolve("strict", ScopeTarget::Tenant(t.b))
            .await
            .expect("resolves");
        assert!(
            h.base.cache.get(key.as_str(), t.b).is_some(),
            "the descendant's value is cached before the change"
        );
    };

    warm().await;
    h.set(
        &conn,
        &actor(t.root),
        &key,
        t.a,
        TenantAccess::ReadOnly,
        Some(ABSENT_RESTRICTION_TAG),
    )
    .await
    .expect("sets");
    h.service.evict(&key, t.a).await.expect("evicts");
    assert!(
        h.base.cache.get(key.as_str(), t.b).is_none(),
        "the set evicted it"
    );

    // Cached again, so the clear has something of its own to evict.
    warm().await;
    let tag = h
        .service
        .read(&conn, &actor(t.root), &key, t.a)
        .await
        .expect("reads")
        .etag;
    h.clear(&conn, &actor(t.root), &key, t.a, Some(tag.as_str()))
        .await
        .expect("clears");
    h.service.evict(&key, t.a).await.expect("evicts");
    assert!(
        h.base.cache.get(key.as_str(), t.b).is_none(),
        "and so did the clear"
    );
}

// ---------------------------------------------------------------------------
// The key's mutation lock
// ---------------------------------------------------------------------------

mod locking {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::domain::activation::testing::InProcessLocks;
    use crate::domain::activation::{HeldKey, KeyLocks};

    fn locked_service(h: Harness, locks: &Arc<InProcessLocks>) -> (Harness, Service) {
        let service = AccessService::new(
            DeclarationRepo,
            AccessRepo,
            Arc::clone(&h.audit),
            Arc::clone(&h.base.hierarchy) as Arc<dyn crate::domain::resolution::TenantHierarchy>,
            Arc::new(FixedScope(h.base.tree.root)),
            Arc::clone(&h.base.cache),
        )
        .with_locks(Arc::clone(locks) as Arc<dyn KeyLocks>);
        (h, service)
    }

    #[tokio::test]
    async fn a_restriction_changes_under_the_keys_lock_and_releases_it_before_answering() {
        let locks = InProcessLocks::generous();
        let (h, service) = locked_service(Harness::new().await, &locks);
        let key = h.key("strict");
        let seen_held = AtomicBool::new(false);

        let outcome = service
            .locked(&key, || async {
                seen_held.store(locks.is_held(key.as_str()), Ordering::SeqCst);
                Ok::<_, DomainError>(7)
            })
            .await;

        assert_eq!(outcome.expect("ran"), 7);
        assert!(
            seen_held.load(Ordering::SeqCst),
            "the change ran under the lock"
        );
        assert!(
            !locks.is_held(key.as_str()),
            "released and awaited before the answer"
        );
        assert_eq!(locks.released.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_lock_is_released_when_the_change_itself_fails() {
        let locks = InProcessLocks::generous();
        let (h, service) = locked_service(Harness::new().await, &locks);
        let key = h.key("strict");

        let outcome: Result<(), DomainError> = service
            .locked(&key, || async {
                Err(DomainError::PreconditionFailed {
                    detail: "stale".to_owned(),
                })
            })
            .await;

        assert!(matches!(
            outcome,
            Err(DomainError::PreconditionFailed { .. })
        ));
        assert!(!locks.is_held(key.as_str()));
    }

    #[tokio::test]
    async fn a_wait_that_runs_out_answers_unavailable_and_never_runs_the_change() {
        let locks = InProcessLocks::with_budget(Duration::from_millis(40));
        let (h, service) = locked_service(Harness::new().await, &locks);
        let key = h.key("strict");
        let owner = locks.hold(key.as_str());
        let ran = AtomicBool::new(false);

        let outcome = service
            .locked(&key, || async {
                ran.store(true, Ordering::SeqCst);
                Ok::<_, DomainError>(())
            })
            .await;

        assert!(
            matches!(outcome, Err(DomainError::Unavailable { .. })),
            "{outcome:?}"
        );
        assert!(!ran.load(Ordering::SeqCst), "nothing stored");
        assert!(locks.is_held(key.as_str()), "still its owner's");
        Box::new(owner).release().await;
    }

    #[tokio::test]
    async fn the_precheck_refuses_without_contending_for_the_lock() {
        let locks = InProcessLocks::generous();
        let (h, service) = locked_service(Harness::new().await, &locks);
        h.base
            .declare("strict", scope_class::CASCADING, json!(false))
            .await;
        let t = &h.base.tree;
        let conn = h.base.db.conn().expect("connection");

        // A target outside the caller's reach, an `overridable` row, a key the
        // caller cannot see: each is refused before any lock is asked for.
        let denied = service.authorized_hierarchy_chains(&actor(t.a), t.c).await;
        assert!(
            matches!(denied, Err(DomainError::Unauthorized { .. })),
            "the target check refuses a sibling branch"
        );
        let chains = service
            .authorized_hierarchy_chains(&actor(t.root), t.a)
            .await
            .expect("chains");
        let invalid = service
            .precheck_set(
                &conn,
                &actor(t.root),
                &chains,
                &h.key("strict"),
                t.a,
                TenantAccess::Overridable,
            )
            .await;
        assert!(
            matches!(invalid, Err(DomainError::Validation { .. })),
            "{invalid:?}"
        );
        let absent = service
            .precheck_clear(&conn, &actor(t.root), &chains, &h.key("undeclared"), t.a)
            .await;
        assert!(
            matches!(absent, Err(DomainError::NotFound { .. })),
            "{absent:?}"
        );
        service
            .precheck_set(
                &conn,
                &actor(t.root),
                &chains,
                &h.key("strict"),
                t.a,
                TenantAccess::Hidden,
            )
            .await
            .expect("a change that may go ahead");

        assert_eq!(locks.asked.lock().expect("asked").len(), 0);
    }

    #[tokio::test]
    async fn without_a_lock_bound_the_change_simply_runs() {
        let h = Harness::new().await;
        let outcome = h
            .service
            .locked(&h.key("strict"), || async { Ok::<_, DomainError>("ran") })
            .await;
        assert_eq!(outcome.expect("ran"), "ran");
    }
}

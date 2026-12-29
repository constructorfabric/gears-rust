//! The resolver over the real repositories and an in-memory database.
//!
//! The tree is `root → a → b`, with `c` a sibling of `a` and `s` a standalone
//! child of `a`. Rows are written through the value repository directly: the
//! write path is a later feature, and the resolver's contract is about what it
//! reads.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use settings_service_sdk::EffectiveSource;
use uuid::Uuid;

use toolkit_security::AccessScope;

use crate::domain::error::DomainError;
use crate::domain::metric_labels::ReadSource;
use crate::domain::resolution::{EffectiveValue, ScopeTarget, TenantHierarchy, scope_class};
use crate::domain::validation::TypeReader;
use settings_service_sdk::SettingKey;

use crate::test_support::{ResolutionHarness as Harness, SECRET};

fn tenant(id: Uuid) -> ScopeTarget {
    ScopeTarget::Tenant(id)
}

#[tokio::test]
async fn a_global_setting_reads_its_platform_row_and_is_inherited_by_tenants() {
    let h = Harness::new().await;
    let d = h
        .declare("proxy_enabled", scope_class::GLOBAL, json!(false))
        .await;
    h.set(d, h.tree.root, json!(true)).await;

    let at_platform = h
        .resolve("proxy_enabled", ScopeTarget::Platform)
        .await
        .expect("resolves");
    assert_eq!(at_platform.value, json!(true));
    assert_eq!(at_platform.source, EffectiveSource::OwnOverride);
    assert_eq!(at_platform.source_scope.as_deref(), Some("/"));
    assert_eq!(at_platform.scope, "/");

    // A tenant is served the platform value read-only: not its own override.
    let at_b = h
        .resolve("proxy_enabled", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(at_b.value, json!(true));
    assert_eq!(at_b.source, EffectiveSource::Inherited);
    assert_eq!(at_b.source_scope.as_deref(), Some("/"));
    assert!(
        at_b.own_row.is_none(),
        "a tenant has no row of its own for a global setting"
    );
    assert_eq!(
        h.hierarchy.chain_calls(),
        0,
        "a global setting never asks for ancestry"
    );
}

#[tokio::test]
async fn a_global_setting_without_a_platform_row_is_its_schema_default() {
    let h = Harness::new().await;
    h.declare("proxy_enabled", scope_class::GLOBAL, json!(false))
        .await;
    let v = h
        .resolve("proxy_enabled", ScopeTarget::Platform)
        .await
        .expect("resolves");
    assert_eq!(v.value, json!(false));
    assert_eq!(v.source, EffectiveSource::SchemaDefault);
    assert_eq!(v.source_scope, None);
    assert_eq!(v.trail.len(), 1);
    assert!(!v.trail[0].has_override);
}

#[tokio::test]
async fn a_cascading_setting_prefers_the_deepest_valid_override() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.tree;

    // Nothing anywhere: the Schema Default with a null source scope.
    let v = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert_eq!(
        (v.source, v.source_scope.clone()),
        (EffectiveSource::SchemaDefault, None)
    );
    assert_eq!(
        v.trail.iter().map(|e| e.tenant_id).collect::<Vec<_>>(),
        vec![t.root, t.a, t.b]
    );

    h.set(d, t.root, json!(true)).await;
    h.cache.invalidate_key(h.key("strict").as_str());
    let v = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert_eq!(v.source, EffectiveSource::Inherited);
    assert_eq!(v.source_scope.as_deref(), Some("/"));

    // A deeper ancestor override wins over the platform one.
    h.set(d, t.a, json!(false)).await;
    h.cache.invalidate_key(h.key("strict").as_str());
    let v = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert_eq!(v.value, json!(false));
    assert_eq!(v.source, EffectiveSource::Inherited);
    assert_eq!(v.source_scope, Some(format!("/tenants/{}", t.a)));
    let provided: Vec<Uuid> = v
        .trail
        .iter()
        .filter(|e| e.provided_value)
        .map(|e| e.tenant_id)
        .collect();
    assert_eq!(provided, vec![t.a]);

    // Its own row wins over every ancestor.
    h.set(d, t.b, json!(true)).await;
    h.cache.invalidate_key(h.key("strict").as_str());
    let v = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert_eq!(v.source, EffectiveSource::OwnOverride);
    assert_eq!(v.source_scope, Some(format!("/tenants/{}", t.b)));
    assert!(v.own_row.is_some());

    // A sibling's row never enters the walk or the trail.
    h.set(d, t.c, json!(false)).await;
    h.cache.invalidate_key(h.key("strict").as_str());
    let v = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert!(v.trail.iter().all(|e| e.tenant_id != t.c));
    assert_eq!(v.value, json!(true));
}

#[tokio::test]
async fn a_local_setting_never_inherits() {
    let h = Harness::new().await;
    let d = h
        .declare("cpu_share", scope_class::LOCAL, json!(false))
        .await;
    h.set(d, h.tree.a, json!(true)).await;

    let at_b = h
        .resolve("cpu_share", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(at_b.source, EffectiveSource::SchemaDefault);
    assert_eq!(at_b.trail.len(), 1, "only the requested scope is inspected");

    let at_a = h
        .resolve("cpu_share", tenant(h.tree.a))
        .await
        .expect("resolves");
    assert_eq!(
        (at_a.value.clone(), at_a.source),
        (json!(true), EffectiveSource::OwnOverride)
    );
    assert_eq!(
        h.hierarchy.chain_calls(),
        0,
        "a local setting never asks for ancestry"
    );
}

#[tokio::test]
async fn a_flagged_override_is_skipped_never_served_and_never_an_error() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.tree;
    h.set(d, t.a, json!(true)).await;
    h.set_flagged(d, t.b, json!("not-a-bool")).await;

    let v = h
        .resolve("strict", tenant(t.b))
        .await
        .expect("a flagged row is not an error");
    assert_eq!(v.value, json!(true), "the nearest valid ancestor is served");
    assert_eq!(v.source, EffectiveSource::Inherited);
    let own = v
        .own_row
        .as_ref()
        .expect("the flagged row is still reported as the scope's own");
    assert!(own.needs_review);
    assert_eq!(
        own.needs_review_detail.as_deref(),
        Some("no longer validates")
    );
    assert!(
        v.trail
            .iter()
            .any(|e| e.tenant_id == t.b && e.needs_review && !e.provided_value)
    );

    // With no valid ancestor the walk ends at the Schema Default.
    let d2 = h
        .declare("other", scope_class::CASCADING, json!(false))
        .await;
    h.set_flagged(d2, t.b, json!("bad")).await;
    let v = h.resolve("other", tenant(t.b)).await.expect("resolves");
    assert_eq!(
        (v.value.clone(), v.source),
        (json!(false), EffectiveSource::SchemaDefault)
    );

    // A local setting's flagged row falls straight through to the default.
    let d3 = h
        .declare("local_flag", scope_class::LOCAL, json!(false))
        .await;
    h.set_flagged(d3, t.a, json!("bad")).await;
    let v = h
        .resolve("local_flag", tenant(t.a))
        .await
        .expect("resolves");
    assert_eq!(v.source, EffectiveSource::SchemaDefault);
    assert!(v.own_row.as_ref().is_some_and(|o| o.needs_review));
}

#[tokio::test]
async fn retired_not_found_and_unavailable_are_distinct_and_never_a_default() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;

    match h.resolve("ghost", tenant(h.tree.b)).await {
        Err(DomainError::NotFound { resource }) => assert_eq!(resource, "declaration"),
        other => panic!("expected not-found, got {other:?}"),
    }

    h.retire(d).await;
    match h.resolve("strict", tenant(h.tree.b)).await {
        Err(DomainError::Retired { key }) => assert_eq!(key, h.key("strict").to_string()),
        other => panic!("expected retired, got {other:?}"),
    }

    let d2 = h
        .declare("other", scope_class::CASCADING, json!(false))
        .await;
    h.set(d2, h.tree.root, json!(true)).await;
    h.hierarchy.set_unavailable(true);
    match h.resolve("other", tenant(h.tree.b)).await {
        Err(DomainError::Unavailable { .. }) => {}
        other => panic!("expected unavailable rather than a substituted default, got {other:?}"),
    }
    // A global setting needs no ancestry and still resolves.
    let d3 = h.declare("global", scope_class::GLOBAL, json!(false)).await;
    h.set(d3, h.tree.root, json!(true)).await;
    assert_eq!(
        h.resolve("global", tenant(h.tree.b))
            .await
            .expect("resolves")
            .value,
        json!(true)
    );
}

#[tokio::test]
async fn an_explicit_null_is_told_from_an_unset_value_by_source_alone() {
    let h = Harness::new().await;
    let d = h.declare("nullable", scope_class::LOCAL, Value::Null).await;
    let unset = h
        .resolve("nullable", tenant(h.tree.a))
        .await
        .expect("resolves");
    h.set(d, h.tree.b, Value::Null).await;
    let set = h
        .resolve("nullable", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(unset.value, set.value, "the values are indistinguishable");
    assert_eq!(unset.source, EffectiveSource::SchemaDefault);
    assert_eq!(set.source, EffectiveSource::OwnOverride);
}

#[tokio::test]
async fn a_secret_row_resolves_to_its_handle_never_plaintext() {
    let h = Harness::new().await;
    let d = h
        .declare_typed(
            "api_token",
            scope_class::CASCADING,
            json!(""),
            SECRET,
            "secret",
        )
        .await;
    h.set_secret(d, h.tree.root, "credstore:abc").await;
    let v = h
        .resolve("api_token", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(v.value, json!("credstore:abc"));
    assert!(v.secret_backed);
    assert_eq!(v.traits["secret"], json!(true));
    assert_eq!(v.data_classification, "secret");
}

#[tokio::test]
async fn a_read_that_began_before_an_invalidation_does_not_repopulate_the_cache() {
    let h = Harness::new().await;
    h.declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let key = h.key("strict");

    // A writer commits and evicts while this read is mid-walk: the hook fires
    // from inside the ancestry lookup, after the read left the cache
    // empty-handed and before it stores what it resolved.
    let cache = Arc::clone(&h.cache);
    let evicted = key.clone();
    *h.hierarchy.on_chain.lock().expect("lock") = Some(Box::new(move || {
        cache.invalidate_key(evicted.as_str());
    }));
    h.resolve("strict", tenant(h.tree.b))
        .await
        .expect("resolves");
    // What the read brought back may predate the write; it is not served for
    // another time-to-live.
    assert!(
        h.cache.get(key.as_str(), h.tree.b).is_none(),
        "a read older than the eviction does not repopulate"
    );

    // The next read resolves afresh and is cached again.
    h.resolve("strict", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert!(h.cache.get(key.as_str(), h.tree.b).is_some());
}

#[tokio::test]
async fn a_second_read_is_served_from_cache_and_invalidation_re_resolves() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let first = h
        .resolve("strict", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(h.hierarchy.chain_calls(), 1);

    // A row written behind the cache's back is invisible until eviction: the
    // second read touched neither the database nor the resolver.
    h.set(d, h.tree.a, json!(true)).await;
    let second = h
        .resolve("strict", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert!(
        Arc::ptr_eq(&first, &second),
        "the very entry populated by the first read"
    );
    assert_eq!(h.hierarchy.chain_calls(), 1);

    h.cache.invalidate(
        h.key("strict").as_str(),
        scope_class::CASCADING,
        Some(h.tree.a),
    );
    let third = h
        .resolve("strict", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(
        third.value,
        json!(true),
        "descendants re-resolve after a key-wide eviction"
    );
    assert_eq!(h.hierarchy.chain_calls(), 2);
}

#[tokio::test]
async fn an_entry_past_the_ttl_is_re_resolved() {
    let h = Harness::with_ttl(Duration::ZERO).await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    h.resolve("strict", tenant(h.tree.b))
        .await
        .expect("resolves");
    h.set(d, h.tree.b, json!(true)).await;
    std::thread::sleep(Duration::from_millis(2));
    let v = h
        .resolve("strict", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(
        v.value,
        json!(true),
        "a missed invalidation heals within the time-to-live"
    );
}

#[tokio::test]
async fn a_bulk_read_shares_one_ancestry_and_answers_every_key() {
    let h = Harness::new().await;
    let good = h
        .declare("good", scope_class::CASCADING, json!(false))
        .await;
    let retired = h
        .declare("retired", scope_class::CASCADING, json!(false))
        .await;
    h.set(good, h.tree.a, json!(true)).await;
    h.retire(retired).await;

    let conn = h.db.conn().expect("connection");
    let keys = vec![h.key("good"), h.key("ghost"), h.key("retired")];
    let outcomes = h
        .resolver
        .resolve_bulk(TypeReader::Service, &conn, &keys, tenant(h.tree.b))
        .await
        .expect("the root is known");

    assert_eq!(outcomes.len(), 3);
    assert!(matches!(&outcomes[0].1, Ok(v) if v.value == json!(true)));
    assert!(matches!(&outcomes[1].1, Err(DomainError::NotFound { .. })));
    assert!(matches!(&outcomes[2].1, Err(DomainError::Retired { .. })));
    assert_eq!(
        h.hierarchy.chain_calls(),
        1,
        "one ancestry lookup for the whole batch"
    );
}

#[tokio::test]
async fn the_trail_carries_setter_identity_for_the_administrative_projection() {
    let h = Harness::new().await;
    let decl = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    h.set(decl, h.tree.a, json!(true)).await;
    let value = h
        .resolve("strict", tenant(h.tree.b))
        .await
        .expect("resolves");
    let at_a = value
        .trail
        .iter()
        .find(|e| e.tenant_id == h.tree.a)
        .expect("a is on the trail");
    assert_eq!(
        at_a.set_by.as_deref(),
        Some(format!("admin-of-{}", h.tree.a).as_str())
    );
    assert!(at_a.last_change_at.is_some());
    assert_eq!(value.resolved_row_last_change_at, at_a.last_change_at);
    let at_b = value
        .trail
        .iter()
        .find(|e| e.tenant_id == h.tree.b)
        .expect("b is on the trail");
    assert_eq!(at_b.set_by, None);
}

mod access {
    //! Effective access over the harness: the strictest row on the chain.

    use serde_json::json;
    use toolkit_security::AccessScope;

    use crate::domain::access::{AccessRepository, RestrictionDraft, TenantAccess};
    use crate::domain::resolution::{ScopeTarget, scope_class};
    use crate::infra::storage::access_repo::AccessRepo;
    use crate::test_support::ResolutionHarness;

    #[tokio::test]
    async fn a_fresh_setting_is_overridable_everywhere_and_creates_no_row() {
        let h = ResolutionHarness::new().await;
        let d = h.declare("strict", scope_class::GLOBAL, json!(false)).await;
        let conn = h.db.conn().expect("connection");
        for target in [ScopeTarget::Platform, ScopeTarget::Tenant(h.tree.b)] {
            let access = h
                .resolver
                .effective_access(&conn, d, target)
                .await
                .expect("resolves");
            assert_eq!(access.access, TenantAccess::Overridable);
            assert_eq!(access.supplied_by, None);
        }
        assert!(
            AccessRepo
                .find_one(&conn, &AccessScope::allow_all(), d, h.tree.b)
                .await
                .expect("lookup")
                .is_none(),
            "reading creates nothing"
        );
        assert!(
            h.hierarchy.chain_calls() >= 1,
            "access walks the chain even for a global setting"
        );
    }

    #[tokio::test]
    async fn the_strictest_ancestor_row_wins_and_siblings_are_unaffected() {
        let h = ResolutionHarness::new().await;
        let d = h
            .declare("strict", scope_class::CASCADING, json!(false))
            .await;
        let conn = h.db.conn().expect("connection");
        let all = AccessScope::allow_all();
        let t = &h.tree;
        for (tenant, access) in [(t.a, TenantAccess::Hidden), (t.b, TenantAccess::ReadOnly)] {
            AccessRepo
                .upsert(
                    &conn,
                    &all,
                    RestrictionDraft {
                        declaration_id: d,
                        tenant_id: tenant,
                        access,
                        set_by: "root-admin".to_owned(),
                        set_by_tenant: None,
                    },
                    None,
                )
                .await
                .expect("row");
        }
        let at_b = h
            .resolver
            .effective_access(&conn, d, ScopeTarget::Tenant(t.b))
            .await
            .expect("resolves");
        assert_eq!(
            at_b.access,
            TenantAccess::Hidden,
            "the ancestor's hidden dominates"
        );
        assert_eq!(at_b.supplied_by, Some(t.a));
        let at_c = h
            .resolver
            .effective_access(&conn, d, ScopeTarget::Tenant(t.c))
            .await
            .expect("resolves");
        assert_eq!(
            at_c.access,
            TenantAccess::Overridable,
            "a sibling branch is untouched"
        );

        // The value still resolves for the hidden tenant: access gates the
        // caller, never the value, and the in-process reader is not gated.
        h.set(d, t.a, json!(true)).await;
        let value = h
            .resolve("strict", ScopeTarget::Tenant(t.b))
            .await
            .expect("resolves");
        assert_eq!(value.value, json!(true));
    }
}

/// The review listing's rows over `tenants`, under an unrestricted caller.
async fn review_rows(h: &Harness, tenants: &[Uuid]) -> Vec<crate::domain::value::StoredValue> {
    use crate::domain::category::visibility::DomainVisibility;
    use crate::domain::value::ReviewRequest;
    let conn = h.db.conn().expect("connection");
    let query = toolkit_odata::ODataQuery::default();
    h.resolver
        .review_page(
            &conn,
            &ReviewRequest {
                scope: &AccessScope::allow_all(),
                visibility: &DomainVisibility::Unrestricted,
                hidden_for: &[],
                tenant_ids: tenants,
                declarations: None,
                query: &query,
            },
        )
        .await
        .expect("listing")
        .items
}

#[tokio::test]
async fn a_flagged_override_stays_in_storage_and_is_what_the_administrative_listing_shows() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.tree;

    // One flagged row and one sound row on the same setting.
    h.set_flagged(d, t.a, json!("no longer a boolean")).await;
    h.set(d, t.c, json!(true)).await;

    // The resolver skips the flagged row without serving or deleting it: `a`
    // falls through to the Schema Default while the row is still there.
    let resolved = h
        .resolve("strict", ScopeTarget::Tenant(t.a))
        .await
        .expect("resolves");
    assert_eq!(resolved.value, json!(false));
    assert_eq!(resolved.source, EffectiveSource::SchemaDefault);

    // The administrative listing is the other half: it reads rows rather than
    // resolved values, so the flagged one is exactly what it reports, with the
    // detail that explains it.
    let (mut tenants, _) = h
        .hierarchy
        .descendants_bfs(t.root, 100)
        .await
        .expect("descendants");
    tenants.push(t.root);
    let flagged = review_rows(&h, &tenants).await;
    assert_eq!(flagged.len(), 1);
    assert_eq!(flagged[0].tenant_id, t.a);
    assert_eq!(flagged[0].value, Some(json!("no longer a boolean")));
    assert!(flagged[0].needs_review);
    assert!(flagged[0].needs_review_detail.is_some());
}

#[tokio::test]
async fn the_flagged_listing_stops_at_a_standalone_descendant() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.tree;

    // `s` is standalone below `a`, and holds a flagged row of its own.
    h.set_flagged(d, t.a, json!("bad at a")).await;
    h.set_flagged(d, t.s, json!("bad at s")).await;

    // The listing walks the caller's subtree as the hierarchy reports it, and
    // the hierarchy does not traverse into a standalone tenant from above.
    let (mut tenants, _) = h
        .hierarchy
        .descendants_bfs(t.root, 100)
        .await
        .expect("descendants");
    tenants.push(t.root);
    assert!(!tenants.contains(&t.s), "the subtree stops at the seam");
    let flagged = review_rows(&h, &tenants).await;
    let listed: Vec<uuid::Uuid> = flagged.iter().map(|r| r.tenant_id).collect();
    assert_eq!(listed, vec![t.a]);

    // The row is there; it is simply not this caller's to see. Asked for
    // directly, the standalone tenant's own listing reports it.
    let own = review_rows(&h, &[t.s]).await;
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].value, Some(json!("bad at s")));
}

#[tokio::test]
async fn a_key_stale_after_a_category_rename_is_absent_exactly_as_one_never_declared_is() {
    let h = Harness::new().await;
    let declared = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let _ = declared;
    let t = &h.tree;

    // The category slug rides inside the key, so a setting filed under a
    // renamed category answers at its new key and no alias is kept. Nothing
    // resolves the old spelling, and nothing distinguishes it from a spelling
    // that was never declared: both are the same absence.
    let stale = SettingKey::contributed(
        "cf",
        "demo",
        "renamed_away",
        "strict",
        std::num::NonZeroU32::MIN,
    )
    .expect("well-formed");
    let never = SettingKey::contributed(
        "cf",
        "demo",
        "renamed_away",
        "never_existed",
        std::num::NonZeroU32::MIN,
    )
    .expect("well-formed");

    let conn = h.db.conn().expect("connection");
    let stale_outcome = h
        .resolver
        .resolve(TypeReader::Service, &conn, &stale, ScopeTarget::Tenant(t.a))
        .await;
    let never_outcome = h
        .resolver
        .resolve(TypeReader::Service, &conn, &never, ScopeTarget::Tenant(t.a))
        .await;
    assert!(
        matches!(&stale_outcome, Err(DomainError::NotFound { resource }) if *resource == "declaration"),
        "{stale_outcome:?}"
    );
    assert!(
        matches!(&never_outcome, Err(DomainError::NotFound { resource }) if *resource == "declaration"),
        "{never_outcome:?}"
    );
    assert_eq!(
        format!("{:?}", stale_outcome.err()),
        format!("{:?}", never_outcome.err()),
        "the two absences are indistinguishable"
    );
}

// --- The fallback: what a scope resolves to without its own row -------------

/// What `resolve` answers for `name` at `at` once the scope's own row is
/// gone — the ground truth the fallback must equal.
async fn without_own_row(h: &Harness, d: Uuid, name: &str, at: Uuid) -> Arc<EffectiveValue> {
    use crate::domain::value::ValueRepository;
    let conn = h.db.conn().expect("connection");
    let all = AccessScope::allow_all();
    let own = crate::infra::storage::value_repo::ValueRepo
        .find_one(&conn, &all, d, at)
        .await
        .expect("lookup")
        .expect("own row");
    crate::infra::storage::value_repo::ValueRepo
        .delete(&conn, &all, d, at, own.last_change_at)
        .await
        .expect("delete own row");
    h.cache.invalidate_key(h.key(name).as_str());
    h.resolve(name, tenant(at)).await.expect("resolves")
}

#[tokio::test]
async fn the_fallback_is_what_the_scope_resolves_to_without_its_own_row() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.tree;

    // No override of its own: the fallback is the value, with the same source.
    h.set(d, t.a, json!(true)).await;
    let inherited = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert_eq!(inherited.source, EffectiveSource::Inherited);
    assert_eq!(inherited.fallback.clone(), inherited.value);
    assert_eq!(inherited.fallback_source, inherited.source);
    assert_eq!(inherited.fallback_scope, inherited.source_scope);

    // Its own override: the value is its own, the fallback the nearest valid
    // ancestor's — the Default column beside the Custom one.
    h.set(d, t.b, json!(false)).await;
    h.cache.invalidate_key(h.key("strict").as_str());
    let own = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert_eq!(
        (own.value.clone(), own.source),
        (json!(false), EffectiveSource::OwnOverride)
    );
    assert_eq!(own.fallback.clone(), json!(true));
    assert_eq!(own.fallback_source, EffectiveSource::Inherited);
    assert_eq!(own.fallback_scope, Some(format!("/tenants/{}", t.a)));

    // And it is exactly what the scope resolves to once the row is reverted.
    let reverted = without_own_row(&h, d, "strict", t.b).await;
    assert_eq!(reverted.value, own.fallback);
    assert_eq!(reverted.source, own.fallback_source);
    assert_eq!(reverted.source_scope, own.fallback_scope.clone());
}

#[tokio::test]
async fn an_own_override_with_no_ancestor_override_falls_back_to_the_schema_default() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.tree;
    h.set(d, t.b, json!(true)).await;
    let at_b = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert_eq!(at_b.source, EffectiveSource::OwnOverride);
    assert_eq!(at_b.fallback.clone(), json!(false));
    assert_eq!(at_b.fallback_source, EffectiveSource::SchemaDefault);
    assert_eq!(at_b.fallback_scope, None);

    // At the platform there is nothing above: the fallback is the default.
    h.set(d, t.root, json!(true)).await;
    h.cache.invalidate_key(h.key("strict").as_str());
    let at_root = h
        .resolve("strict", ScopeTarget::Platform)
        .await
        .expect("resolves");
    assert_eq!(at_root.source, EffectiveSource::OwnOverride);
    assert_eq!(
        (
            at_root.fallback.clone(),
            at_root.fallback_source,
            at_root.fallback_scope.clone()
        ),
        (json!(false), EffectiveSource::SchemaDefault, None)
    );
}

#[tokio::test]
async fn a_local_setting_falls_back_to_the_schema_default_whatever_an_ancestor_holds() {
    let h = Harness::new().await;
    let d = h
        .declare("per_tenant", scope_class::LOCAL, json!(false))
        .await;
    let t = &h.tree;
    h.set(d, t.a, json!(true)).await;
    h.set(d, t.b, json!(true)).await;
    let at_b = h
        .resolve("per_tenant", tenant(t.b))
        .await
        .expect("resolves");
    assert_eq!(at_b.source, EffectiveSource::OwnOverride);
    assert_eq!(
        (
            at_b.fallback.clone(),
            at_b.fallback_source,
            at_b.fallback_scope.clone()
        ),
        (json!(false), EffectiveSource::SchemaDefault, None),
        "a local setting never inherits, so it never falls back to an ancestor"
    );
}

#[tokio::test]
async fn a_global_setting_falls_back_to_its_default_at_the_platform_and_to_the_platform_row_below()
{
    let h = Harness::new().await;
    let d = h
        .declare("proxy_enabled", scope_class::GLOBAL, json!(false))
        .await;
    h.set(d, h.tree.root, json!(true)).await;
    let at_platform = h
        .resolve("proxy_enabled", ScopeTarget::Platform)
        .await
        .expect("resolves");
    assert_eq!(
        (
            at_platform.fallback.clone(),
            at_platform.fallback_source,
            at_platform.fallback_scope.clone()
        ),
        (json!(false), EffectiveSource::SchemaDefault, None)
    );
    // A tenant has no row of its own for a global setting: its fallback is the
    // platform value it is served, as its value is.
    let at_b = h
        .resolve("proxy_enabled", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(at_b.fallback.clone(), at_b.value);
    assert_eq!(at_b.fallback_source, EffectiveSource::Inherited);
    assert_eq!(at_b.fallback_scope.as_deref(), Some("/"));
}

#[tokio::test]
async fn a_flagged_ancestor_is_skipped_by_the_fallback_walk_as_by_resolution() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.tree;
    h.set(d, t.root, json!(true)).await;
    h.set_flagged(d, t.a, json!(false)).await;
    h.set(d, t.b, json!(false)).await;
    let at_b = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    assert_eq!(at_b.source, EffectiveSource::OwnOverride);
    assert_eq!(
        at_b.fallback.clone(),
        json!(true),
        "the flagged row at `a` is skipped"
    );
    assert_eq!(at_b.fallback_scope.as_deref(), Some("/"));
    let reverted = without_own_row(&h, d, "strict", t.b).await;
    assert_eq!(reverted.value, at_b.fallback);
    assert_eq!(reverted.source_scope, at_b.fallback_scope.clone());
}

#[tokio::test]
async fn a_secret_setting_falls_back_to_a_handle_never_plaintext() {
    let h = Harness::new().await;
    let d = h
        .declare_typed(
            "api_token",
            scope_class::CASCADING,
            json!(""),
            SECRET,
            "secret",
        )
        .await;
    h.set_secret(d, h.tree.root, "credstore:root").await;
    h.set_secret(d, h.tree.b, "credstore:b").await;
    let at_b = h
        .resolve("api_token", tenant(h.tree.b))
        .await
        .expect("resolves");
    assert_eq!(at_b.value, json!("credstore:b"));
    // The reference, as the value is: the administrative rendering masks
    // both by the declaration's classification, and no plaintext exists here.
    assert_eq!(at_b.fallback.clone(), json!("credstore:root"));
    assert_eq!(at_b.fallback_source, EffectiveSource::Inherited);
    assert_eq!(at_b.data_classification, "secret");
}

#[tokio::test]
async fn a_standalone_tenant_falls_back_along_its_own_chain_only() {
    // `s` is a standalone child of `a`; `c` a sibling subtree. Inheritance
    // flows into `s` unchanged, so its fallback is `a`'s value — what it would
    // resolve to without its own row — and never a scope outside its chain.
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.tree;
    h.set(d, t.root, json!(true)).await;
    h.set(d, t.a, json!(false)).await;
    h.set(d, t.c, json!(true)).await;
    h.set(d, t.s, json!(true)).await;
    let at_s = h.resolve("strict", tenant(t.s)).await.expect("resolves");
    assert_eq!(at_s.source, EffectiveSource::OwnOverride);
    assert_eq!(at_s.fallback.clone(), json!(false));
    assert_eq!(at_s.fallback_scope, Some(format!("/tenants/{}", t.a)));
    assert!(at_s.trail.iter().all(|e| e.tenant_id != t.c));
    let reverted = without_own_row(&h, d, "strict", t.s).await;
    assert_eq!(reverted.value, at_s.fallback);
    assert_eq!(reverted.source_scope, at_s.fallback_scope.clone());
}

#[tokio::test]
async fn the_bulk_read_carries_the_same_fallback_as_the_single_read() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let other = h
        .declare("other", scope_class::CASCADING, json!(true))
        .await;
    let t = &h.tree;
    h.set(d, t.a, json!(true)).await;
    h.set(d, t.b, json!(false)).await;
    h.set(other, t.b, json!(false)).await;
    let single_strict = h.resolve("strict", tenant(t.b)).await.expect("resolves");
    let single_other = h.resolve("other", tenant(t.b)).await.expect("resolves");
    let conn = h.db.conn().expect("connection");
    let bulk = h
        .resolver
        .resolve_bulk(
            TypeReader::Service,
            &conn,
            &[h.key("strict"), h.key("other")],
            tenant(t.b),
        )
        .await
        .expect("the root is known");
    let by_key: std::collections::HashMap<String, Arc<EffectiveValue>> = bulk
        .into_iter()
        .map(|(k, r)| (k.to_string(), r.expect("resolves")))
        .collect();
    for (single, key) in [(single_strict, "strict"), (single_other, "other")] {
        let from_bulk = &by_key[&h.key(key).to_string()];
        assert_eq!(from_bulk.fallback.clone(), single.fallback.clone(), "{key}");
        assert_eq!(from_bulk.fallback_source, single.fallback_source, "{key}");
        assert_eq!(from_bulk.fallback_scope, single.fallback_scope, "{key}");
    }
    assert_eq!(by_key[&h.key("strict").to_string()].fallback, json!(true));
    assert_eq!(by_key[&h.key("other").to_string()].fallback, json!(true));
}

#[tokio::test]
async fn a_subtree_is_resolved_in_one_pass_under_the_same_fallthrough_as_a_read() {
    // One key at many tenants: the target's chain once, one set query, each
    // descendant's chain from the walk's links — and the same answer a read
    // of each descendant gives, flagged rows skipped and secrets as tokens.
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!("default"))
        .await;
    let t = &h.tree;
    h.set(d, t.root, json!("root")).await;
    // Flagged at `a`: `a` and `b` fall through to the root's row.
    h.set_flagged(d, t.a, json!("bad at a")).await;
    h.set(d, t.c, json!("at c")).await;
    let conn = h.db.conn().expect("connection");
    let declaration = h
        .resolver
        .find_declaration(&conn, &h.key("strict"))
        .await
        .expect("lookup")
        .expect("declared");

    let subtree = h.hierarchy.subtree(t.root, 100).await.expect("subtree");
    let asked = h.hierarchy.chain_calls();
    let values = h
        .resolver
        .resolve_subtree(&conn, &declaration, ScopeTarget::Platform, &subtree)
        .await
        .expect("resolves");
    assert_eq!(
        h.hierarchy.chain_calls(),
        asked,
        "the root's chain is known; nothing else is asked per descendant"
    );
    assert_eq!(
        values.iter().map(|v| v.tenant_id).collect::<Vec<_>>(),
        subtree.order,
        "one value per descendant, in walk order"
    );
    let by_tenant: std::collections::HashMap<Uuid, &super::SubtreeValue> =
        values.iter().map(|v| (v.tenant_id, v)).collect();
    assert!(
        !by_tenant.contains_key(&t.s),
        "a standalone descendant was not walked, so it is not resolved"
    );
    assert_eq!(
        (by_tenant[&t.a].value.clone(), by_tenant[&t.a].source_tenant),
        (json!("root"), Some(t.root))
    );
    assert_eq!(by_tenant[&t.b].source_tenant, Some(t.root));
    assert_eq!(
        (by_tenant[&t.c].value.clone(), by_tenant[&t.c].source_tenant),
        (json!("at c"), Some(t.c))
    );
    assert_eq!(by_tenant[&t.b].scope, format!("/tenants/{}", t.b));
    for value in &values {
        let read = h
            .resolver
            .resolve(
                TypeReader::Service,
                &conn,
                &h.key("strict"),
                ScopeTarget::Tenant(value.tenant_id),
            )
            .await
            .expect("reads");
        assert_eq!(read.value, value.value, "{}", value.tenant_id);
        assert_eq!(
            read.source_scope,
            value
                .source_tenant
                .map(|source| crate::domain::resolution::scope_path(source, t.root)),
            "{}",
            value.tenant_id
        );
    }

    // From a tenant: the chain above it is fetched once, the rest is the links'.
    let below = h.hierarchy.subtree(t.a, 100).await.expect("subtree");
    let asked = h.hierarchy.chain_calls();
    let values = h
        .resolver
        .resolve_subtree(&conn, &declaration, ScopeTarget::Tenant(t.a), &below)
        .await
        .expect("resolves");
    assert_eq!(
        h.hierarchy.chain_calls(),
        asked + 1,
        "the target's chain, once"
    );
    assert_eq!(values.len(), 1);
    assert_eq!(
        (values[0].tenant_id, values[0].source_tenant),
        (t.b, Some(t.root))
    );
}

#[tokio::test]
async fn a_subtree_walk_reads_each_class_the_way_a_read_does() {
    let h = Harness::new().await;
    let t = &h.tree;
    let everywhere = h
        .declare("everywhere", scope_class::GLOBAL, json!("default"))
        .await;
    h.set(everywhere, t.root, json!("platform")).await;
    let here = h
        .declare("here", scope_class::LOCAL, json!("default"))
        .await;
    h.set(here, t.b, json!("b's own")).await;
    let conn = h.db.conn().expect("connection");
    let subtree = h.hierarchy.subtree(t.root, 100).await.expect("subtree");

    let global = h
        .resolver
        .find_declaration(&conn, &h.key("everywhere"))
        .await
        .expect("lookup")
        .expect("declared");
    let values = h
        .resolver
        .resolve_subtree(&conn, &global, ScopeTarget::Platform, &subtree)
        .await
        .expect("resolves");
    assert!(
        values
            .iter()
            .all(|v| v.value == json!("platform") && v.source_tenant == Some(t.root)),
        "a global setting is the platform row everywhere: {values:?}"
    );

    let local = h
        .resolver
        .find_declaration(&conn, &h.key("here"))
        .await
        .expect("lookup")
        .expect("declared");
    let values = h
        .resolver
        .resolve_subtree(&conn, &local, ScopeTarget::Platform, &subtree)
        .await
        .expect("resolves");
    for value in &values {
        if value.tenant_id == t.b {
            assert_eq!(
                (value.value.clone(), value.source_tenant),
                (json!("b's own"), Some(t.b))
            );
        } else {
            assert_eq!(
                (value.value.clone(), value.source_tenant),
                (json!("default"), None),
                "a local setting is never inherited: {}",
                value.tenant_id
            );
        }
    }

    // A retired declaration is the distinct retired outcome, as on a read.
    h.retire(here).await;
    let retired = h
        .resolver
        .find_declaration(&conn, &h.key("here"))
        .await
        .expect("lookup")
        .expect("declared");
    assert!(matches!(
        h.resolver
            .resolve_subtree(&conn, &retired, ScopeTarget::Platform, &subtree)
            .await,
        Err(DomainError::Retired { .. })
    ));
}

#[tokio::test]
async fn the_named_keys_a_caller_may_see_come_from_one_read_through_the_pages_own_gates() {
    use crate::domain::access::TenantAccess;
    use crate::domain::category::visibility::DomainVisibility;
    use crate::domain::declaration::repo::DeclarationRepository as _;
    use crate::infra::storage::declaration_repo::DeclarationRepo;

    let h = Harness::new().await;
    let open = h.declare("open", scope_class::CASCADING, json!(1)).await;
    let walled = h.declare("walled", scope_class::CASCADING, json!(1)).await;
    let concealed = h
        .declare("concealed", scope_class::CASCADING, json!(1))
        .await;
    h.bind_domain(walled, "commercial").await;
    {
        use crate::domain::access::AccessRepository as _;
        let conn = h.db.conn().expect("connection");
        crate::infra::storage::access_repo::AccessRepo
            .upsert(
                &conn,
                &AccessScope::allow_all(),
                crate::domain::access::RestrictionDraft {
                    declaration_id: concealed,
                    tenant_id: h.tree.a,
                    access: TenantAccess::Hidden,
                    set_by: "test".to_owned(),
                    set_by_tenant: None,
                },
                None,
            )
            .await
            .expect("restriction");
    }
    let named: Vec<String> = ["open", "walled", "concealed", "never_declared"]
        .iter()
        .map(|n| h.key(n).to_string())
        .collect();
    let conn = h.db.conn().expect("connection");
    let chain = vec![h.tree.root, h.tree.a];
    let seen = |visibility: DomainVisibility, scope: AccessScope, chain: Vec<Uuid>| {
        let (conn, named) = (&conn, &named);
        async move {
            let mut keys = DeclarationRepo
                .visible_keys(conn, &scope, &visibility, &chain, named)
                .await
                .expect("keys");
            keys.sort();
            keys
        }
    };
    let key = |n: &str| h.key(n).to_string();

    // Another domain's administrator, on a chain that hides one setting: only
    // the undomained, unhidden one; a key never declared is not an answer.
    assert_eq!(
        seen(
            DomainVisibility::Restricted(vec!["infra".to_owned()]),
            AccessScope::allow_all(),
            chain.clone()
        )
        .await,
        vec![key("open")]
    );
    // The domain's own administrator sees its setting too, still not the hidden.
    assert_eq!(
        seen(
            DomainVisibility::Restricted(vec!["commercial".to_owned()]),
            AccessScope::allow_all(),
            chain.clone()
        )
        .await,
        {
            let mut v = vec![key("open"), key("walled")];
            v.sort();
            v
        }
    );
    // A chain with no restriction on it hides nothing.
    assert_eq!(
        seen(
            DomainVisibility::Unrestricted,
            AccessScope::allow_all(),
            vec![h.tree.root]
        )
        .await
        .len(),
        3
    );
    // A grant on one declaration leaves the others unseen.
    assert_eq!(
        seen(
            DomainVisibility::Unrestricted,
            AccessScope::for_resource(open),
            Vec::new()
        )
        .await,
        vec![key("open")]
    );
}

#[tokio::test]
async fn a_browse_batch_reads_the_values_once_whatever_its_size() {
    use crate::domain::declaration::DeclarationRepository as _;
    let (h, recorder) = Harness::recorded().await;
    let (root, b) = (h.tree.root, h.tree.b);
    let mut ids = Vec::new();
    for i in 0..12 {
        let class = [
            scope_class::GLOBAL,
            scope_class::CASCADING,
            scope_class::LOCAL,
        ][i % 3];
        let id = h
            .declare(&format!("bulk_{i:02}"), class, json!("default"))
            .await;
        h.set(id, root, json!(format!("root-{i}"))).await;
        if i.is_multiple_of(2) {
            h.set(id, b, json!(format!("own-{i}"))).await;
        }
        ids.push(id);
    }
    let conn = h.db.conn().expect("connection");
    let declarations = crate::infra::storage::declaration_repo::DeclarationRepo
        .find_by_ids(&conn, &AccessScope::allow_all(), &ids)
        .await
        .expect("declarations");
    assert_eq!(declarations.len(), 12);
    recorder.clear();
    let outcomes = h
        .resolver
        .resolve_declarations(TypeReader::Service, &conn, &declarations, tenant(b))
        .await;
    assert_eq!(value_reads(&recorder), 1, "one value read for the batch");
    assert_eq!(h.hierarchy.chain_calls(), 1, "one chain for the batch");
    for (declaration, outcome) in declarations.iter().zip(outcomes) {
        let effective = outcome.expect("resolves");
        let i: usize = declaration.leaf_slug[5..].parse().expect("index");
        let own = i.is_multiple_of(2);
        let expected = match (declaration.scope_class.as_str(), own) {
            (scope_class::GLOBAL, _) | (scope_class::CASCADING, false) => format!("root-{i}"),
            (_, true) => format!("own-{i}"),
            // A local setting reads its own row only: none, so its default.
            (_, false) => "default".to_owned(),
        };
        assert_eq!(effective.value, json!(expected), "{}", declaration.key);
        if declaration.scope_class == scope_class::GLOBAL {
            assert!(effective.own_row.is_none(), "{}", declaration.key);
        }
    }
}

#[tokio::test]
async fn a_batch_whose_chain_cannot_be_read_fails_each_miss_and_serves_the_cached() {
    use crate::domain::declaration::DeclarationRepository as _;
    let h = Harness::new().await;
    let b = h.tree.b;
    let cached = h.declare("warm", scope_class::CASCADING, json!("x")).await;
    let cold = h.declare("cold", scope_class::CASCADING, json!("x")).await;
    let conn = h.db.conn().expect("connection");
    let declarations = crate::infra::storage::declaration_repo::DeclarationRepo
        .find_by_ids(&conn, &AccessScope::allow_all(), &[cached, cold])
        .await
        .expect("declarations");
    h.resolve("warm", tenant(b)).await.expect("warms the cache");
    h.hierarchy.set_unavailable(true);
    let mut outcomes = h
        .resolver
        .resolve_declarations(TypeReader::Service, &conn, &declarations, tenant(b))
        .await;
    let first_cold = declarations
        .iter()
        .position(|d| d.id == cold)
        .expect("cold");
    let failed = outcomes.remove(first_cold);
    assert!(
        matches!(failed, Err(DomainError::Unavailable { .. })),
        "{failed:?}"
    );
    assert!(outcomes.remove(0).is_ok(), "the cached one is served");
}

/// A validator that counts the trait lookups it is asked for.
struct CountingValidator {
    inner: crate::infra::type_validator::GtsTypeValidator<crate::test_support::FakeSource>,
    traits: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl crate::domain::validation::TypeValidator for CountingValidator {
    async fn ensure_value_type(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
    ) -> Result<Result<(), crate::domain::validation::ValueTypeRefusal>, DomainError> {
        self.inner.ensure_value_type(reader, value_type_id).await
    }

    async fn validate_value(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
        value: &Value,
    ) -> Result<crate::domain::validation::ValidationResult, DomainError> {
        self.inner
            .validate_value(reader, value_type_id, value)
            .await
    }

    async fn resolve_traits(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
    ) -> Result<crate::domain::validation::TraitSet, DomainError> {
        self.traits
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.resolve_traits(reader, value_type_id).await
    }
}

/// A resolver over the harness's database with a cache and a source of value
/// types of its own, and the count of what it asked that source.
fn counted(
    h: &Harness,
    source: crate::test_support::FakeSource,
) -> (
    crate::domain::resolution::ValueResolver<
        crate::infra::storage::declaration_repo::DeclarationRepo,
        crate::infra::storage::value_repo::ValueRepo,
        crate::infra::storage::access_repo::AccessRepo,
    >,
    Arc<CountingValidator>,
) {
    let counting = Arc::new(CountingValidator {
        inner: crate::infra::type_validator::GtsTypeValidator::new(source),
        traits: std::sync::atomic::AtomicUsize::new(0),
    });
    let resolver = crate::domain::resolution::ValueResolver::new(
        crate::infra::storage::declaration_repo::DeclarationRepo,
        crate::infra::storage::value_repo::ValueRepo,
        crate::infra::storage::access_repo::AccessRepo,
        Arc::clone(&h.hierarchy) as Arc<dyn TenantHierarchy>,
        Arc::new(crate::test_support::FixedScope(h.tree.root)),
        Arc::clone(&counting) as Arc<dyn crate::domain::validation::TypeValidator>,
        Arc::new(crate::domain::resolution::EffectiveCache::new(
            Duration::from_secs(30),
        )),
    );
    (resolver, counting)
}

/// How many times a counted source was asked for a type's traits.
fn asked(counting: &CountingValidator) -> usize {
    counting.traits.load(std::sync::atomic::Ordering::SeqCst)
}

async fn declarations_of(
    h: &Harness,
    ids: &[Uuid],
) -> Vec<crate::domain::declaration::Declaration> {
    use crate::domain::declaration::DeclarationRepository as _;
    let conn = h.db.conn().expect("connection");
    crate::infra::storage::declaration_repo::DeclarationRepo
        .find_by_ids(&conn, &AccessScope::allow_all(), ids)
        .await
        .expect("declarations")
}

fn value_reads(recorder: &toolkit_db::test_support::QueryRecorder) -> usize {
    recorder
        .events()
        .iter()
        .filter(|event| event.table.as_deref() == Some("setting_values"))
        .count()
}

#[tokio::test]
async fn a_batch_resolves_exactly_as_the_single_reads_do() {
    let h = Harness::new().await;
    let (root, a, b) = (h.tree.root, h.tree.a, h.tree.b);
    let global = h.declare("g", scope_class::GLOBAL, json!("d")).await;
    h.set(global, root, json!("g-root")).await;
    let cascading = h.declare("c", scope_class::CASCADING, json!("d")).await;
    for (tenant, value) in [(root, "c-root"), (a, "c-a"), (b, "c-b")] {
        h.set(cascading, tenant, json!(value)).await;
    }
    let local = h.declare("l", scope_class::LOCAL, json!("d")).await;
    h.set(local, b, json!("l-b")).await;
    h.set(local, root, json!("l-root")).await;
    let flagged = h.declare("f", scope_class::CASCADING, json!("d")).await;
    h.set(flagged, root, json!("f-root")).await;
    h.set_flagged(flagged, b, json!("f-bad")).await;
    let secret = h
        .declare_typed("s", scope_class::CASCADING, json!("d"), SECRET, "secret")
        .await;
    h.set_secret(secret, root, "handle").await;
    let subject = h.declare("x", scope_class::CASCADING, json!("d")).await;
    h.set(subject, root, json!("x-root")).await;
    h.set_for_subject(subject, b, json!("x-subject")).await;
    let retired = h.declare("r", scope_class::CASCADING, json!("d")).await;
    h.retire(retired).await;
    let warm = h.declare("w", scope_class::CASCADING, json!("d")).await;
    h.set(warm, a, json!("w-a")).await;
    h.resolve("w", tenant(b)).await.expect("warms the cache");

    let ids = [
        global, cascading, local, flagged, secret, subject, retired, warm,
    ];
    let declarations = declarations_of(&h, &ids).await;
    let conn = h.db.conn().expect("connection");
    let bulk = h
        .resolver
        .resolve_declarations(TypeReader::Service, &conn, &declarations, tenant(b))
        .await;
    for (declaration, outcome) in declarations.iter().zip(bulk) {
        let name = declaration.leaf_slug.as_str();
        // `w` was cached before the batch: for it the test only shows that the
        // cached entry is served and equals a re-read, not that the bulk walk
        // computed it.
        if name != "w" {
            h.cache.invalidate_key(&declaration.key);
        }
        let single = h.resolve(name, tenant(b)).await;
        match (outcome, single) {
            (Ok(bulk), Ok(single)) => assert_eq!(*bulk, *single, "{name}"),
            (Err(DomainError::Retired { .. }), Err(DomainError::Retired { .. })) => {}
            (bulk, single) => panic!("{name}: {bulk:?} against {single:?}"),
        }
    }
}

#[tokio::test]
async fn global_and_local_misses_resolve_without_the_chain() {
    let h = Harness::new().await;
    let (root, b) = (h.tree.root, h.tree.b);
    let global = h.declare("g", scope_class::GLOBAL, json!("d")).await;
    h.set(global, root, json!("g-root")).await;
    let local = h.declare("l", scope_class::LOCAL, json!("d")).await;
    h.set(local, b, json!("l-b")).await;
    let cascading = h.declare("c", scope_class::CASCADING, json!("d")).await;
    let declarations = declarations_of(&h, &[global, local]).await;
    let conn = h.db.conn().expect("connection");
    h.hierarchy.set_unavailable(true);
    let outcomes = h
        .resolver
        .resolve_declarations(TypeReader::Service, &conn, &declarations, tenant(b))
        .await;
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    assert_eq!(h.hierarchy.chain_calls(), 0, "no chain for them");

    // A cascading miss in the same batch is the only one that fails.
    let mixed = declarations_of(&h, &[global, local, cascading]).await;
    let outcomes = h
        .resolver
        .resolve_declarations(TypeReader::Service, &conn, &mixed, tenant(b))
        .await;
    for (declaration, outcome) in mixed.iter().zip(outcomes) {
        if declaration.scope_class == scope_class::CASCADING {
            assert!(matches!(outcome, Err(DomainError::Unavailable { .. })));
        } else {
            assert!(outcome.is_ok(), "{}", declaration.key);
        }
    }
}

#[tokio::test]
async fn a_second_identical_batch_is_served_from_the_cache() {
    let (h, recorder) = Harness::recorded().await;
    let b = h.tree.b;
    let mut ids = Vec::new();
    for i in 0..4 {
        ids.push(
            h.declare(&format!("d{i}"), scope_class::CASCADING, json!("d"))
                .await,
        );
    }
    let declarations = declarations_of(&h, &ids).await;
    let conn = h.db.conn().expect("connection");
    let first = h
        .resolver
        .resolve_declarations(TypeReader::Service, &conn, &declarations, tenant(b))
        .await;
    assert!(first.iter().all(Result::is_ok));
    recorder.clear();
    let second = h
        .resolver
        .resolve_declarations(TypeReader::Service, &conn, &declarations, tenant(b))
        .await;
    assert!(second.iter().all(Result::is_ok));
    assert_eq!(value_reads(&recorder), 0, "the batch populated the cache");
}

#[tokio::test]
async fn a_batch_asks_the_registry_once_per_distinct_value_type() {
    let h = Harness::new().await;
    let b = h.tree.b;
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            h.declare(&format!("flag{i}"), scope_class::CASCADING, json!(true))
                .await,
        );
    }
    for i in 0..2 {
        ids.push(
            h.declare_typed(
                &format!("text{i}"),
                scope_class::CASCADING,
                json!("t"),
                crate::test_support::TEXT,
                "public",
            )
            .await,
        );
    }
    let (resolver, counting) = counted(&h, crate::test_support::resolution_catalogue());
    let declarations = declarations_of(&h, &ids).await;
    let conn = h.db.conn().expect("connection");
    let outcomes = resolver
        .resolve_declarations(TypeReader::Service, &conn, &declarations, tenant(b))
        .await;
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    assert_eq!(counting.traits.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_value_served_with_what_one_caller_may_see_is_kept_for_nobody_else() {
    // The cache answers every caller of the process. A type of the platform is
    // the same to all of them; one a tenant owns, or one this caller was not
    // shown, is not: the value is resolved again for the next caller, under
    // that caller's own read of the type.
    const TENANTS_OWN: &str = "gts.acme.demo.values.tenants_own.v1~";
    const UNKNOWN: &str = "gts.acme.demo.values.never_registered.v1~";
    let h = Harness::new().await;
    let source = || {
        crate::test_support::resolution_catalogue().with_tenant_type(
            TENANTS_OWN,
            json!({
                "$id": format!("gts://{TENANTS_OWN}"),
                "type": "string",
                "x-gts-traits": { "multiline": true }
            }),
        )
    };
    let conn = h.db.conn().expect("connection");
    for (name, value_type, traits, lookups) in [
        ("shared", crate::test_support::TEXT, json!({}), 1),
        ("owned", TENANTS_OWN, json!({ "multiline": true }), 2),
        ("unseen", UNKNOWN, json!({}), 2),
    ] {
        h.declare_typed(
            name,
            scope_class::CASCADING,
            json!("t"),
            value_type,
            "public",
        )
        .await;
        let (resolver, counting) = counted(&h, source());
        for caller in [h.tree.a, h.tree.b] {
            let ctx = crate::test_support::context_for(caller);
            let read = resolver
                .resolve(
                    TypeReader::Caller(&ctx),
                    &conn,
                    &h.key(name),
                    tenant(h.tree.b),
                )
                .await
                .expect("resolves");
            assert_eq!(read.traits, traits, "{name}");
        }
        assert_eq!(asked(&counting), lookups, "{name}");
    }
}

#[tokio::test]
async fn a_batch_waits_for_a_registry_that_is_down_once_per_value_type() {
    let h = Harness::new().await;
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            h.declare(&format!("flag{i}"), scope_class::CASCADING, json!(true))
                .await,
        );
    }
    let (resolver, counting) = counted(
        &h,
        crate::test_support::FakeSource {
            unavailable: true,
            ..crate::test_support::resolution_catalogue()
        },
    );
    let declarations = declarations_of(&h, &ids).await;
    let conn = h.db.conn().expect("connection");
    let outcomes = resolver
        .resolve_declarations(TypeReader::Service, &conn, &declarations, tenant(h.tree.b))
        .await;
    assert_eq!(outcomes.len(), 3);
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, Err(DomainError::Unavailable { .. }))),
        "{outcomes:?}"
    );
    assert_eq!(asked(&counting), 1);
}

// ---- The reader boundary's report: the resolver reports, the reader records.

#[tokio::test]
async fn a_reader_resolve_reports_a_cache_hit_as_the_cache_source() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    h.set(d, h.tree.a, json!(true)).await;
    h.resolve("strict", tenant(h.tree.b))
        .await
        .expect("fills the cache");
    let conn = h.db.conn().expect("connection");

    let read = h
        .resolver
        .resolve_for_reader(
            TypeReader::Service,
            &conn,
            &h.key("strict"),
            tenant(h.tree.b),
        )
        .await
        .expect("resolves");

    assert_eq!(read.source, ReadSource::Cache);
    assert_eq!(read.value.value, json!(true));
}

#[tokio::test]
async fn a_reader_resolve_reports_a_resolving_miss_with_a_non_zero_span() {
    let h = Harness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    h.set(d, h.tree.a, json!(true)).await;
    let conn = h.db.conn().expect("connection");

    let read = h
        .resolver
        .resolve_for_reader(
            TypeReader::Service,
            &conn,
            &h.key("strict"),
            tenant(h.tree.b),
        )
        .await
        .expect("resolves");

    assert_eq!(read.source, ReadSource::Resolve);
    assert_eq!(read.value.value, json!(true));
    assert!(
        read.elapsed > Duration::ZERO,
        "the span runs from the cache lookup to the outcome, the walk included"
    );
}

#[tokio::test]
async fn a_reader_resolve_passes_an_error_through_unchanged() {
    let h = Harness::new().await;
    let gone = h.declare("gone", scope_class::LOCAL, json!(1)).await;
    h.retire(gone).await;
    h.declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let conn = h.db.conn().expect("connection");

    let err = h
        .resolver
        .resolve_for_reader(
            TypeReader::Service,
            &conn,
            &h.key("ghost"),
            tenant(h.tree.b),
        )
        .await
        .expect_err("not found");
    assert!(matches!(err, DomainError::NotFound { .. }), "{err:?}");

    let err = h
        .resolver
        .resolve_for_reader(TypeReader::Service, &conn, &h.key("gone"), tenant(h.tree.b))
        .await
        .expect_err("retired");
    assert!(matches!(err, DomainError::Retired { .. }), "{err:?}");

    h.hierarchy.set_unavailable(true);
    let err = h
        .resolver
        .resolve_for_reader(
            TypeReader::Service,
            &conn,
            &h.key("strict"),
            tenant(h.tree.b),
        )
        .await
        .expect_err("unavailable");
    assert!(matches!(err, DomainError::Unavailable { .. }), "{err:?}");
}

#[tokio::test]
async fn a_bulk_reader_resolve_reports_each_key_and_fails_the_request_without_the_root() {
    let h = Harness::new().await;
    for name in ["one", "two", "three"] {
        h.declare(name, scope_class::CASCADING, json!(1)).await;
    }
    h.resolve("one", tenant(h.tree.b))
        .await
        .expect("fills the cache for one key");
    let keys = [h.key("one"), h.key("two"), h.key("three")];
    let conn = h.db.conn().expect("connection");

    let reports = h
        .resolver
        .resolve_bulk_for_reader(TypeReader::Service, &conn, &keys, tenant(h.tree.b))
        .await
        .expect("served");

    let sources: Vec<ReadSource> = reports
        .iter()
        .map(|(_, read)| read.as_ref().expect("resolves").source)
        .collect();
    assert_eq!(
        sources,
        vec![ReadSource::Cache, ReadSource::Resolve, ReadSource::Resolve]
    );

    h.platform.go_down();
    let err = h
        .resolver
        .resolve_bulk_for_reader(TypeReader::Service, &conn, &keys, tenant(h.tree.b))
        .await
        .expect_err("no key can be resolved without the root");
    assert!(matches!(err, DomainError::Unavailable { .. }), "{err:?}");
}

#[tokio::test]
async fn a_plain_resolve_reports_nothing_for_a_reader_to_record() {
    // The administrative read, the write path's resolves, the secret path and
    // subtree resolution all go through `resolve`, whose answer is the value
    // alone: there is no report for anything to record.
    let h = Harness::new().await;
    h.declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let conn = h.db.conn().expect("connection");
    let value: Arc<EffectiveValue> = h
        .resolver
        .resolve(
            TypeReader::Service,
            &conn,
            &h.key("strict"),
            tenant(h.tree.b),
        )
        .await
        .expect("resolves");
    assert_eq!(value.value, json!(false));
}

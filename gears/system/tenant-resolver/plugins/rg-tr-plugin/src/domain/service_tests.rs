// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-12-15 by Constructor Tech

use std::sync::Arc;

use async_trait::async_trait;
use resource_group_sdk::TENANT_GROUP_TYPE_ID;
use resource_group_sdk::api::PlatformResourceGroupReadApi;
use resource_group_sdk::models::{
    GroupHierarchy, GroupHierarchyWithDepth, ResourceGroup, ResourceGroupMembership,
    ResourceGroupWithDepth,
};
use tenant_resolver_sdk::error::not_found_tenant_id;
use tenant_resolver_sdk::testing::conformance;
use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetDescendantsOptions, GetRootTenantOptions,
    GetTenantOptions, GetTenantsRequest, IsAncestorOptions, TenantId, TenantInfo,
    TenantResolverPluginBackend, TenantStatus, is_tenant_not_found,
};
use toolkit::api::odata::MAX_FILTER_LEN;
use toolkit_canonical_errors::CanonicalError;
use toolkit_gts::gts_id;
use toolkit_odata::ast::{CompareOperator, Expr, Value};
use toolkit_odata::{CursorV1, ODataQuery, Page, PageInfo, SortDir};
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::domain::service::{Service, ids_per_list_request};

// -- Mock RG hierarchy --

struct MockRgHierarchy {
    /// Default items returned for any `get_group_ancestors` call (legacy).
    ancestors: Vec<ResourceGroupWithDepth>,
    /// Default items returned for any `get_group_descendants` call (legacy).
    descendants: Vec<ResourceGroupWithDepth>,
    /// Optional per-`group_id` dispatch for `get_group_ancestors`.
    ancestors_by_id: std::collections::HashMap<Uuid, Vec<ResourceGroupWithDepth>>,
    /// Optional per-`group_id` dispatch for `get_group_descendants`.
    descendants_by_id: std::collections::HashMap<Uuid, Vec<ResourceGroupWithDepth>>,
}

impl MockRgHierarchy {
    fn descendants_only(descendants: Vec<ResourceGroupWithDepth>) -> Self {
        Self {
            ancestors: vec![],
            descendants,
            ancestors_by_id: std::collections::HashMap::new(),
            descendants_by_id: std::collections::HashMap::new(),
        }
    }

    fn ancestors_only(ancestors: Vec<ResourceGroupWithDepth>) -> Self {
        Self {
            ancestors,
            descendants: vec![],
            ancestors_by_id: std::collections::HashMap::new(),
            descendants_by_id: std::collections::HashMap::new(),
        }
    }

    /// Build a mock whose `get_group_ancestors` dispatches by `group_id`.
    /// Use this when a test exercises multiple distinct queries that need
    /// to return different ancestor chains — prevents existence checks from
    /// passing by accident when the mock would otherwise return the same
    /// list regardless of which `group_id` was asked for.
    fn ancestors_by_id(map: std::collections::HashMap<Uuid, Vec<ResourceGroupWithDepth>>) -> Self {
        Self {
            ancestors: vec![],
            descendants: vec![],
            ancestors_by_id: map,
            descendants_by_id: std::collections::HashMap::new(),
        }
    }
}

#[async_trait]
impl PlatformResourceGroupReadApi for MockRgHierarchy {
    async fn get_group_descendants(
        &self,
        _ctx: &PlatformSecurityContext,
        group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        // Precedence: if per-id dispatch is configured, honor it strictly —
        // unknown ids return an empty page (simulates "group not found").
        // Otherwise fall back to the flat list. Real RG returns the subtree
        // anchored at `group_id`, so depth=0 is the group itself.
        let items = if self.descendants_by_id.is_empty() {
            self.descendants.clone()
        } else {
            self.descendants_by_id
                .get(&group_id)
                .cloned()
                .unwrap_or_default()
        };
        Ok(Page {
            items,
            page_info: PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit: 100,
            },
        })
    }

    async fn get_group_ancestors(
        &self,
        _ctx: &PlatformSecurityContext,
        group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        // See `get_group_descendants` for precedence rules.
        let items = if self.ancestors_by_id.is_empty() {
            self.ancestors.clone()
        } else {
            self.ancestors_by_id
                .get(&group_id)
                .cloned()
                .unwrap_or_default()
        };
        Ok(Page {
            items,
            page_info: PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit: 100,
            },
        })
    }

    async fn list_groups(
        &self,
        _ctx: &PlatformSecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroup>, CanonicalError> {
        // Flatten every `ResourceGroupWithDepth` known to the mock (ancestors
        // + descendants + per-id dispatches) into `ResourceGroup` entries,
        // deduplicated by id, then apply the `OData $filter` predicate so
        // tests cannot pass merely because the mock returned everything.
        // See `group_matches_filter` for the predicate subset honoured.
        let mut seen = std::collections::HashSet::new();
        let mut items: Vec<ResourceGroup> = Vec::new();
        let filter_expr = query.filter();
        let flatten = |src: &[ResourceGroupWithDepth],
                       seen: &mut std::collections::HashSet<Uuid>,
                       items: &mut Vec<ResourceGroup>| {
            for g in src {
                if filter_expr.is_some_and(|e| !group_matches_filter(g, e)) {
                    continue;
                }
                if seen.insert(g.id) {
                    items.push(ResourceGroup {
                        id: g.id,
                        code: g.code.clone(),
                        name: g.name.clone(),
                        hierarchy: GroupHierarchy {
                            parent_id: g.hierarchy.parent_id,
                            tenant_id: g.hierarchy.tenant_id,
                        },
                        metadata: g.metadata.clone(),
                    });
                }
            }
        };
        flatten(&self.ancestors, &mut seen, &mut items);
        flatten(&self.descendants, &mut seen, &mut items);
        for v in self.ancestors_by_id.values() {
            flatten(v, &mut seen, &mut items);
        }
        for v in self.descendants_by_id.values() {
            flatten(v, &mut seen, &mut items);
        }
        Ok(Page {
            items,
            page_info: PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit: 100,
            },
        })
    }

    async fn get_group(
        &self,
        _ctx: &PlatformSecurityContext,
        _id: Uuid,
    ) -> Result<ResourceGroup, CanonicalError> {
        unimplemented!("MockRgHierarchy models hierarchy reads only")
    }

    async fn list_memberships(
        &self,
        _ctx: &PlatformSecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupMembership>, CanonicalError> {
        unimplemented!("MockRgHierarchy models hierarchy reads only")
    }
}

/// Lightweight `OData $filter` evaluator for the mock `list_groups`.
///
/// Honours the predicate subset the rg-tr-plugin service actually emits *or*
/// that downstream callers (e.g. account-management's soft-delete precondition
/// from PR #1746) may emit against `list_groups`:
///
///   * `id eq <uuid>` / `id ne <uuid>` / `id in (<uuid>, …)`
///   * `hierarchy/parent_id eq <uuid>` / `... ne <uuid>` / `... in (…)`
///   * `tenant_id eq <uuid>` / `... ne <uuid>` / `... in (…)`
///   * `And` / `Or` / `Not` over the above
///
/// `tenant_id` is a `Uuid` field (never `None`) on every group, so its
/// `eq`/`ne`/`in` semantics use the value directly rather than the
/// `Option`-aware path used for `hierarchy/parent_id`.
///
/// Predicates on identifiers the mock does not understand (e.g. `type eq …`,
/// `name eq …`) are treated as `true` — the mock has only one type-fixture
/// per test, so type filtering would be a no-op anyway. This keeps the
/// evaluator small while still catching regressions where the service stops
/// passing the `id`-style predicates that batch reads depend on.
fn group_matches_filter(g: &ResourceGroupWithDepth, expr: &Expr) -> bool {
    match expr {
        Expr::And(l, r) => group_matches_filter(g, l) && group_matches_filter(g, r),
        Expr::Or(l, r) => group_matches_filter(g, l) || group_matches_filter(g, r),
        Expr::Not(inner) => !group_matches_filter(g, inner),
        Expr::Compare(lhs, op, rhs) => match (lhs.as_ref(), rhs.as_ref()) {
            (Expr::Identifier(name), Expr::Value(Value::Uuid(u))) => {
                let actual: Option<Uuid> = match name.as_str() {
                    "id" => Some(g.id),
                    "hierarchy/parent_id" => g.hierarchy.parent_id,
                    "tenant_id" => Some(g.hierarchy.tenant_id),
                    _ => return true, // unknown identifier — treat as no-op
                };
                match op {
                    CompareOperator::Eq => actual == Some(*u),
                    CompareOperator::Ne => actual != Some(*u),
                    _ => true, // ordering ops are not used on UUIDs
                }
            }
            _ => true,
        },
        Expr::In(lhs, values) => {
            let Expr::Identifier(name) = lhs.as_ref() else {
                return true;
            };
            let actual: Option<Uuid> = match name.as_str() {
                "id" => Some(g.id),
                "hierarchy/parent_id" => g.hierarchy.parent_id,
                "tenant_id" => Some(g.hierarchy.tenant_id),
                _ => return true,
            };
            let Some(actual) = actual else { return false };
            values
                .iter()
                .any(|v| matches!(v, Expr::Value(Value::Uuid(u)) if *u == actual))
        }
        // Other AST shapes (Function, bare Identifier/Value) are not produced
        // by the rg-tr-plugin service today; treat them as pass-through to
        // keep the mock minimal but forward-compatible.
        _ => true,
    }
}

fn make_group(
    id: Uuid,
    name: &str,
    parent_id: Option<Uuid>,
    depth: i32,
    metadata: Option<serde_json::Value>,
) -> ResourceGroupWithDepth {
    ResourceGroupWithDepth {
        id,
        code: TENANT_GROUP_TYPE_ID.to_owned(),
        name: name.to_owned(),
        hierarchy: GroupHierarchyWithDepth {
            parent_id,
            tenant_id: id,
            depth,
        },
        metadata,
    }
}

fn service_with(mock: MockRgHierarchy) -> Service {
    Service::new(Arc::new(mock), vec![TENANT_GROUP_TYPE_ID.to_owned()])
}

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

/// The RG view of `tenants`: each tenant a group of its tenant type (default
/// `TENANT_GROUP_TYPE_ID`) whose metadata carries `status` and
/// `self_managed`, with per-group ancestor and descendant pages as RG
/// returns them (the anchor at depth 0).
fn rg_of(tenants: &[TenantInfo]) -> MockRgHierarchy {
    use std::collections::HashMap;

    let groups: HashMap<Uuid, &TenantInfo> = tenants.iter().map(|t| (t.id.0, t)).collect();
    let group = |t: &TenantInfo, depth: i32| {
        let mut g = make_group(
            t.id.0,
            &t.name,
            t.parent_id.map(|p| p.0),
            depth,
            Some(serde_json::json!({
                "status": serde_json::to_value(t.status).unwrap(),
                "self_managed": t.self_managed,
            })),
        );
        if let Some(code) = &t.tenant_type {
            g.code.clone_from(code);
        }
        g
    };

    let mut ancestors_by_id = HashMap::new();
    let mut descendants_by_id: HashMap<Uuid, Vec<ResourceGroupWithDepth>> = HashMap::new();
    for t in tenants {
        let mut chain = vec![group(t, 0)];
        let mut parent = t.parent_id;
        let mut depth = 0;
        while let Some(p) = parent {
            depth += 1;
            let p = groups[&p.0];
            chain.push(group(p, -depth));
            // `t` is a descendant of `p` at `depth`.
            descendants_by_id
                .entry(p.id.0)
                .or_default()
                .push(group(t, depth));
            parent = p.parent_id;
        }
        ancestors_by_id.insert(t.id.0, chain);
        descendants_by_id
            .entry(t.id.0)
            .or_default()
            .push(group(t, 0));
    }
    MockRgHierarchy {
        ancestors: vec![],
        descendants: vec![],
        ancestors_by_id,
        descendants_by_id,
    }
}

fn backend_of(tenants: &[TenantInfo]) -> Arc<dyn TenantResolverPluginBackend> {
    Arc::new(service_with(rg_of(tenants)))
}

fn assert_tenant_missing<T: std::fmt::Debug>(result: Result<T, CanonicalError>, missing: Uuid) {
    let err = result.expect_err("a tenant NotFound expected");
    assert_eq!(
        not_found_tenant_id(&err),
        Some(TenantId(missing)),
        "expected the tenant NotFound of {missing}, got {err:?}"
    );
}

fn assert_internal<T: std::fmt::Debug>(result: Result<T, CanonicalError>) -> CanonicalError {
    match result {
        Err(err @ CanonicalError::Internal { .. }) => err,
        other => panic!("expected Internal, got {other:?}"),
    }
}

// -- Conformance --

#[tokio::test]
async fn conformance_common() {
    conformance::common(
        |tenants: Vec<TenantInfo>| async move { backend_of(&tenants) },
        Some(TENANT_GROUP_TYPE_ID),
    )
    .await;
}

#[tokio::test]
async fn conformance_hierarchy() {
    conformance::hierarchy(
        |tenants: Vec<TenantInfo>| async move { backend_of(&tenants) },
        Some(TENANT_GROUP_TYPE_ID),
    )
    .await;
}

// -- get_tenant tests --

#[tokio::test]
async fn get_tenant_returns_info() {
    let t1 = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![make_group(t1, "Root", None, 0, None)]);
    let svc = service_with(mock);

    let tenant = svc
        .get_tenant(ctx(), TenantId(t1), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(tenant.id, TenantId(t1));
    assert_eq!(tenant.name, "Root");
    assert_eq!(tenant.status, TenantStatus::Active);
    assert!(!tenant.self_managed);
    assert_eq!(tenant.tenant_type, Some(TENANT_GROUP_TYPE_ID.to_owned()));
}

#[tokio::test]
async fn get_tenant_with_metadata() {
    let t1 = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![make_group(
        t1,
        "Suspended",
        None,
        0,
        Some(serde_json::json!({"status": "suspended", "self_managed": true})),
    )]);
    let svc = service_with(mock);

    let tenant = svc
        .get_tenant(ctx(), TenantId(t1), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(tenant.status, TenantStatus::Suspended);
    assert!(tenant.self_managed);
}

#[tokio::test]
async fn get_tenant_not_found() {
    let mock = MockRgHierarchy::ancestors_only(vec![]);
    let svc = service_with(mock);

    let missing = Uuid::now_v7();
    assert_tenant_missing(
        svc.get_tenant(ctx(), TenantId(missing), GetTenantOptions::new())
            .await,
        missing,
    );
}

// -- Metadata status --

/// Metadata without `status` (existing data) is an active tenant.
#[tokio::test]
async fn missing_status_is_active() {
    let t1 = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![make_group(
        t1,
        "NoStatus",
        None,
        0,
        Some(serde_json::json!({"self_managed": false})),
    )]);
    let svc = service_with(mock);

    let tenant = svc
        .get_tenant(ctx(), TenantId(t1), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(tenant.status, TenantStatus::Active);
}

/// An unrecognized `status` fails closed: `Internal`, never `Active`.
#[tokio::test]
async fn unknown_status_is_internal() {
    let root = Uuid::now_v7();
    let child = Uuid::now_v7();
    for status in [
        serde_json::json!("archived"),
        serde_json::json!("ACTIVE"),
        serde_json::json!(1),
        serde_json::Value::Null,
    ] {
        let bad = make_group(
            child,
            "Bad",
            Some(root),
            0,
            Some(serde_json::json!({ "status": status })),
        );
        let mut bad_below = bad.clone();
        bad_below.hierarchy.depth = 1;
        let mock = MockRgHierarchy {
            ancestors: vec![bad, make_group(root, "Root", None, -1, None)],
            descendants: vec![make_group(root, "Root", None, 0, None), bad_below],
            ancestors_by_id: std::collections::HashMap::new(),
            descendants_by_id: std::collections::HashMap::new(),
        };
        let svc = service_with(mock);

        let err = assert_internal(
            svc.get_tenant(ctx(), TenantId(child), GetTenantOptions::new())
                .await,
        );
        assert!(
            !err.diagnostic().is_some_and(|d| d.contains("archived")),
            "the raw status is not returned: {err}"
        );
        assert_internal(
            svc.get_tenants(ctx(), GetTenantsRequest::new([TenantId(child)]))
                .await,
        );
        assert_internal(
            svc.get_ancestors(ctx(), TenantId(child), GetAncestorsOptions::new())
                .await,
        );
        assert_internal(
            svc.get_descendants(ctx(), TenantId(root), GetDescendantsOptions::new())
                .await,
        );
    }
}

/// Metadata without `self_managed` (existing data) is no barrier.
#[tokio::test]
async fn missing_self_managed_is_no_barrier() {
    let t1 = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![make_group(
        t1,
        "NoFlag",
        None,
        0,
        Some(serde_json::json!({"status": "active"})),
    )]);

    let tenant = service_with(mock)
        .get_tenant(ctx(), TenantId(t1), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert!(!tenant.self_managed);
}

/// A `self_managed` that is no boolean fails closed: `Internal`, never "no
/// barrier", which would open the tenant, and never "barrier", which would
/// drop what the tenant's parents assigned to it.
#[tokio::test]
#[tracing_test::traced_test]
async fn malformed_self_managed_is_internal() {
    let root = Uuid::now_v7();
    let child = Uuid::now_v7();
    for flag in [
        serde_json::json!("SENTINEL_true"),
        serde_json::json!("true"),
        serde_json::json!(1),
        serde_json::Value::Null,
    ] {
        let bad = make_group(
            child,
            "Bad",
            Some(root),
            0,
            Some(serde_json::json!({ "self_managed": flag })),
        );
        let mut bad_below = bad.clone();
        bad_below.hierarchy.depth = 1;
        let svc = service_with(MockRgHierarchy {
            ancestors: vec![bad, make_group(root, "Root", None, -1, None)],
            descendants: vec![make_group(root, "Root", None, 0, None), bad_below],
            ancestors_by_id: std::collections::HashMap::new(),
            descendants_by_id: std::collections::HashMap::new(),
        });

        assert_internal(
            svc.get_tenant(ctx(), TenantId(child), GetTenantOptions::new())
                .await,
        );
        assert_internal(
            svc.get_tenants(ctx(), GetTenantsRequest::new([TenantId(child)]))
                .await,
        );
        for mode in [BarrierMode::Respect, BarrierMode::Ignore] {
            assert_internal(
                svc.get_ancestors(
                    ctx(),
                    TenantId(child),
                    GetAncestorsOptions::new().with_barrier_mode(mode),
                )
                .await,
            );
            assert_internal(
                svc.get_descendants(
                    ctx(),
                    TenantId(root),
                    GetDescendantsOptions::new().with_barrier_mode(mode),
                )
                .await,
            );
            assert_internal(
                svc.is_ancestor(
                    ctx(),
                    TenantId(root),
                    TenantId(child),
                    IsAncestorOptions::new().with_barrier_mode(mode),
                )
                .await,
            );
        }
    }
    assert!(logs_contain("reason=\"malformed_self_managed\""));
    assert!(!logs_contain("SENTINEL"));
}

/// Metadata that a query does not reach cannot fail it: the barrier itself,
/// what is behind it, and what is below `max_depth`. The same rows fail the
/// queries that do reach them.
#[tokio::test]
async fn descendants_ignore_broken_metadata_they_do_not_reach() {
    let root = Uuid::from_u128(1);
    let child = Uuid::from_u128(2);
    let deep = Uuid::from_u128(3);
    let barrier = Uuid::from_u128(4);
    let behind = Uuid::from_u128(5);
    let broken = |self_managed: bool| {
        Some(serde_json::json!({ "status": "archived", "self_managed": self_managed }))
    };
    let tree = |deep_metadata, barrier_metadata, behind_metadata| {
        service_with(MockRgHierarchy::descendants_only(vec![
            make_group(root, "Root", None, 0, None),
            make_group(child, "Child", Some(root), 1, None),
            make_group(deep, "Deep", Some(child), 2, deep_metadata),
            make_group(barrier, "Barrier", Some(root), 1, barrier_metadata),
            make_group(behind, "Behind", Some(barrier), 2, behind_metadata),
        ]))
    };
    let self_managed = Some(serde_json::json!({ "self_managed": true }));
    let malformed_flag = Some(serde_json::json!({ "self_managed": "yes" }));
    let ids = async |svc: &Service, options| {
        svc.get_descendants(ctx(), TenantId(root), options)
            .await
            .map(|page| page.items.iter().map(|t| t.id.0).collect::<Vec<_>>())
    };

    for behind_metadata in [broken(false), malformed_flag.clone()] {
        let svc = tree(None, broken(true), behind_metadata);
        assert_eq!(
            ids(&svc, GetDescendantsOptions::new()).await.unwrap(),
            [child, deep]
        );
        assert_internal(
            ids(
                &svc,
                GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
            )
            .await,
        );
    }

    for deep_metadata in [broken(false), malformed_flag] {
        let svc = tree(deep_metadata, self_managed.clone(), None);
        assert_eq!(
            ids(&svc, GetDescendantsOptions::new().with_max_depth(1))
                .await
                .unwrap(),
            [child]
        );
        assert_internal(ids(&svc, GetDescendantsOptions::new().with_max_depth(2)).await);
        // A status filter selects what is returned, not what is read.
        assert_internal(
            ids(
                &svc,
                GetDescendantsOptions::new().with_status([TenantStatus::Active]),
            )
            .await,
        );
    }
}

/// Resource-group pages by offset, so a group added during the read can repeat
/// a row at a page boundary. The first copy counts, as in the SDK's
/// `paginate`: a later one neither lifts a barrier nor fails the query.
#[tokio::test]
async fn a_repeated_row_counts_once_with_its_first_copy() {
    let root = Uuid::from_u128(1);
    let child = Uuid::from_u128(2);
    let barrier = Uuid::from_u128(3);
    let behind = Uuid::from_u128(4);
    let flag = |value: serde_json::Value| Some(serde_json::json!({ "self_managed": value }));
    let svc = service_with(MockRgHierarchy::descendants_only(vec![
        make_group(root, "Root", None, 0, None),
        make_group(child, "Child", Some(root), 1, None),
        make_group(barrier, "Barrier", Some(root), 1, flag(true.into())),
        make_group(barrier, "Barrier", Some(root), 1, flag(false.into())),
        make_group(child, "Child", Some(root), 1, flag("yes".into())),
        make_group(behind, "Behind", Some(barrier), 2, None),
    ]));

    let page = svc
        .get_descendants(ctx(), TenantId(root), GetDescendantsOptions::new())
        .await
        .unwrap();
    let ids: Vec<Uuid> = page.items.iter().map(|t| t.id.0).collect();
    assert_eq!(ids, [child]);
}

/// As for descendants: an ancestor hidden by a barrier is not read.
#[tokio::test]
async fn ancestors_ignore_broken_metadata_behind_a_barrier() {
    let root = Uuid::now_v7();
    let partner = Uuid::now_v7();
    let child = Uuid::now_v7();
    let self_managed = || Some(serde_json::json!({ "self_managed": true }));
    let broken = || Some(serde_json::json!({ "status": "archived" }));
    let svc = service_with(MockRgHierarchy::ancestors_by_id(
        std::collections::HashMap::from([
            (
                child,
                vec![
                    make_group(child, "Child", Some(partner), 0, None),
                    make_group(partner, "Partner", Some(root), -1, self_managed()),
                    make_group(root, "Root", None, -2, broken()),
                ],
            ),
            (
                partner,
                vec![
                    make_group(partner, "Partner", Some(root), 0, self_managed()),
                    make_group(root, "Root", None, -1, broken()),
                ],
            ),
        ]),
    ));

    for (tenant, visible) in [(child, vec![partner]), (partner, vec![])] {
        let found = svc
            .get_ancestors(ctx(), TenantId(tenant), GetAncestorsOptions::new())
            .await
            .unwrap();
        let ids: Vec<Uuid> = found.ancestors.iter().map(|a| a.id.0).collect();
        assert_eq!(ids, visible);
        // The last visible tenant still names its parent, hidden or not.
        assert_eq!(
            found.ancestors.last().unwrap_or(&found.tenant).parent_id,
            Some(TenantId(root))
        );
        assert!(
            !svc.is_ancestor(
                ctx(),
                TenantId(root),
                TenantId(tenant),
                IsAncestorOptions::new()
            )
            .await
            .unwrap()
            .is_ancestor,
            "a barrier hides the root"
        );

        assert_internal(
            svc.get_ancestors(
                ctx(),
                TenantId(tenant),
                GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
            )
            .await,
        );
        assert_internal(
            svc.is_ancestor(
                ctx(),
                TenantId(root),
                TenantId(tenant),
                IsAncestorOptions::new().with_barrier_mode(BarrierMode::Ignore),
            )
            .await,
        );
    }
    assert!(
        svc.is_ancestor(
            ctx(),
            TenantId(partner),
            TenantId(child),
            IsAncestorOptions::new()
        )
        .await
        .unwrap()
        .is_ancestor,
        "the barrier itself is visible from below"
    );
}

// -- get_root_tenant tests --

#[tokio::test]
async fn get_root_tenant_is_the_only_parentless_tenant() {
    let root = Uuid::now_v7();
    let child = Uuid::now_v7();
    let mut dept = make_group(Uuid::now_v7(), "Dept", None, 0, None);
    dept.code = gts_id!("cf.core.rg.group.v2~x.test._.dept.v1~").to_owned();
    let mock = MockRgHierarchy::ancestors_only(vec![
        make_group(child, "Child", Some(root), 0, None),
        make_group(root, "Root", None, -1, None),
        // A parentless group of another type is not a tenant.
        dept,
    ]);
    let svc = service_with(mock);

    let tenant = svc
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(tenant.id, TenantId(root));
    assert_eq!(tenant.name, "Root");
    assert_eq!(tenant.parent_id, None);
}

#[tokio::test]
async fn get_root_tenant_skips_a_non_tenant_parent() {
    let root = Uuid::now_v7();
    let mut folder = make_group(Uuid::now_v7(), "Folder", None, -1, None);
    folder.code = "gts.cf.test.folder.v1~".to_owned();
    let mut mock = MockRgHierarchy::ancestors_only(vec![
        make_group(root, "Root", Some(folder.id), 0, None),
        folder,
    ]);
    let mut nested = make_group(Uuid::now_v7(), "Nested", Some(root), 1, None);
    nested.code = "gts.cf.test.folder.v1~".to_owned();
    // The child's metadata is irrelevant to the root lookup.
    mock.descendants = vec![
        make_group(
            Uuid::now_v7(),
            "Child",
            Some(nested.id),
            2,
            Some(serde_json::json!({"status": "invalid"})),
        ),
        nested,
    ];
    let svc = service_with(mock);
    let expected = svc
        .get_tenant(ctx(), TenantId(root), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    let actual = svc
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(actual, expected);
    assert_eq!(actual.parent_id, None);
}

/// Two tenant trees break the single-root rule, even when one or both start under a folder.
#[tokio::test]
async fn get_root_tenant_with_two_roots_is_internal() {
    let mut folder = make_group(Uuid::now_v7(), "Folder", None, 0, None);
    folder.code = "gts.cf.test.folder.v1~".to_owned();
    let under_folder = Some(folder.id);
    for (a, b) in [
        (None, None),
        (None, under_folder),
        (under_folder, under_folder),
    ] {
        let svc = service_with(MockRgHierarchy::descendants_only(vec![
            make_group(Uuid::now_v7(), "Root A", a, i32::from(a.is_some()), None),
            make_group(Uuid::now_v7(), "Root B", b, i32::from(b.is_some()), None),
            folder.clone(),
        ]));
        let err = assert_internal(
            svc.get_root_tenant(ctx(), GetRootTenantOptions::new())
                .await,
        );
        assert!(
            err.diagnostic()
                .is_some_and(|d| d.contains("2 root tenants")),
            "parents {a:?}, {b:?}: {:?}",
            err.diagnostic()
        );
    }
}

#[tokio::test]
async fn get_root_tenant_without_a_root_is_internal() {
    let svc = service_with(MockRgHierarchy::ancestors_only(vec![]));

    let err = assert_internal(
        svc.get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await,
    );
    assert!(
        err.diagnostic()
            .is_some_and(|d| d.contains("0 root tenants")),
        "names the count: {:?}",
        err.diagnostic()
    );
}

// -- get_tenants tests --

#[tokio::test]
async fn get_tenants_deduplicates_and_filters_status() {
    // Three tenants in storage:
    //   - `t_active`    — requested, Active    → must be in the result
    //   - `t_suspended` — requested, Suspended → must be filtered by status
    //   - `t_other`     — NOT requested, Active → must be filtered by ID
    // The input list contains `t_active` twice to verify input-dedup.
    //
    // The mock's `list_groups` honours the OData `id in (...)` filter (see
    // `group_matches_filter`), so `t_other` is excluded by the mock unless
    // the service stops emitting that filter, and `t_suspended` is excluded
    // by the service-side status filter on top.
    let t_active = Uuid::now_v7();
    let t_suspended = Uuid::now_v7();
    let t_other = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![
        make_group(
            t_active,
            "Active",
            None,
            0,
            Some(serde_json::json!({"status": "active"})),
        ),
        make_group(
            t_suspended,
            "Suspended",
            None,
            0,
            Some(serde_json::json!({"status": "suspended"})),
        ),
        make_group(
            t_other,
            "Other",
            None,
            0,
            Some(serde_json::json!({"status": "active"})),
        ),
    ]);
    let svc = service_with(mock);

    let result = svc
        .get_tenants(
            ctx(),
            GetTenantsRequest::new([
                TenantId(t_active),
                TenantId(t_active),
                TenantId(t_suspended),
            ])
            .with_status([TenantStatus::Active]),
        )
        .await
        .unwrap()
        .tenants;

    assert_eq!(
        result.len(),
        1,
        "expected exactly one tenant after status filter + dedup"
    );
    assert_eq!(result[0].id, TenantId(t_active));
    assert_eq!(result[0].status, TenantStatus::Active);
    assert!(
        !result.iter().any(|t| t.id == TenantId(t_suspended)),
        "Suspended tenant must be excluded by status filter"
    );
    assert!(
        !result.iter().any(|t| t.id == TenantId(t_other)),
        "Tenant not present in the request must not leak through, even when stored"
    );
}

#[tokio::test]
async fn get_tenants_skips_not_found() {
    let mock = MockRgHierarchy::ancestors_only(vec![]);
    let svc = service_with(mock);

    let result = svc
        .get_tenants(ctx(), GetTenantsRequest::new([TenantId(Uuid::now_v7())]))
        .await
        .unwrap();
    assert!(result.tenants.is_empty());
}

#[tokio::test]
async fn get_tenants_chunks_large_id_lists() {
    // 250 stored tenants, requested in storage order with duplicates mixed in.
    let ids: Vec<Uuid> = (0..250).map(|_| Uuid::now_v7()).collect();
    let stored = ids
        .iter()
        .enumerate()
        .map(|(i, id)| make_group(*id, &format!("T{i}"), None, 0, None))
        .collect();
    let svc = service_with(MockRgHierarchy::ancestors_only(stored));
    let mut requested: Vec<TenantId> = ids.iter().copied().map(TenantId).collect();
    requested.extend(ids.iter().take(10).copied().map(TenantId));

    let result = svc
        .get_tenants(ctx(), GetTenantsRequest::new(requested.clone()))
        .await
        .unwrap()
        .tenants;
    let got: Vec<Uuid> = result.iter().map(|t| t.id.0).collect();
    assert_eq!(got, ids, "every tenant once, chunks merged in input order");

    // Each request carries at most 100 ids and a `$filter` well under 8 KiB.
    let rg = Arc::new(CapturingRg::default());
    let svc = Service::new(rg.clone(), vec![TENANT_GROUP_TYPE_ID.to_owned()]);
    svc.get_tenants(ctx(), GetTenantsRequest::new(requested))
        .await
        .unwrap();
    let filters = rg.filters.lock().unwrap().clone();
    assert_eq!(filters.len(), 3, "250 unique ids are three requests");
    for filter in &filters {
        let text = toolkit_odata::encode_filter(filter).expect("encodable");
        assert!(text.len() < 4 * 1024, "{} bytes", text.len());
    }
}

/// The tenant types share the `$filter` with the ids: the more of them, the
/// fewer ids per request, and no request exceeds the REST server's limit.
#[tokio::test]
async fn get_tenants_chunks_fit_the_filter_limit_with_many_tenant_types() {
    let requested: Vec<TenantId> = (0..100).map(|_| TenantId(Uuid::now_v7())).collect();

    // The largest list the configuration accepts still leaves room for an id.
    let largest = (1..=MAX_FILTER_LEN)
        .take_while(|n| ids_per_list_request(&vec![TENANT_GROUP_TYPE_ID.to_owned(); *n]).is_some())
        .last()
        .expect("one type fits");

    for types in [1, 100, largest] {
        let rg = Arc::new(CapturingRg::default());
        let svc = Service::new(rg.clone(), vec![TENANT_GROUP_TYPE_ID.to_owned(); types]);
        svc.get_tenants(ctx(), GetTenantsRequest::new(requested.clone()))
            .await
            .unwrap();
        // The single-node lookup, the longest of the other filters.
        svc.get_tenant(ctx(), requested[0], GetTenantOptions::new())
            .await
            .unwrap_err();

        let filters = rg.filters.lock().unwrap().clone();
        let lengths: Vec<usize> = filters
            .iter()
            .map(|f| toolkit_odata::encode_filter(f).expect("encodable").len())
            .collect();
        assert!(
            lengths.iter().all(|len| *len <= MAX_FILTER_LEN),
            "{types} types: {lengths:?}"
        );
        // One batch request when everything fits in it, more otherwise.
        assert_eq!(filters.len() == 2, types == 1, "{types} types: {lengths:?}");
    }
}

// -- get_ancestors tests --

#[tokio::test]
async fn get_ancestors_returns_parent_chain() {
    let root = Uuid::now_v7();
    let child = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![
        make_group(child, "Child", Some(root), 0, None),
        make_group(root, "Root", None, -1, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_ancestors(ctx(), TenantId(child), GetAncestorsOptions::new())
        .await
        .unwrap();

    assert_eq!(resp.tenant.id, TenantId(child));
    assert_eq!(resp.ancestors.len(), 1);
    assert_eq!(resp.ancestors[0].id, TenantId(root));
}

#[tokio::test]
async fn get_ancestors_barrier_on_self_returns_empty() {
    let root = Uuid::now_v7();
    let barrier_child = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![
        make_group(
            barrier_child,
            "Barrier",
            Some(root),
            0,
            Some(serde_json::json!({"self_managed": true})),
        ),
        make_group(root, "Root", None, -1, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_ancestors(
            ctx(),
            TenantId(barrier_child),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Respect),
        )
        .await
        .unwrap();

    assert_eq!(resp.tenant.id, TenantId(barrier_child));
    assert!(
        resp.ancestors.is_empty(),
        "self_managed tenant should have no visible ancestors"
    );
}

#[tokio::test]
async fn get_ancestors_barrier_on_ancestor_stops_traversal() {
    let root = Uuid::now_v7();
    let barrier = Uuid::now_v7();
    let child = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![
        make_group(child, "Child", Some(barrier), 0, None),
        make_group(
            barrier,
            "Barrier",
            Some(root),
            -1,
            Some(serde_json::json!({"self_managed": true})),
        ),
        make_group(root, "Root", None, -2, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_ancestors(
            ctx(),
            TenantId(child),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Respect),
        )
        .await
        .unwrap();

    // Should include barrier but not root (stopped at barrier)
    assert_eq!(resp.ancestors.len(), 1);
    assert_eq!(resp.ancestors[0].id, TenantId(barrier));
}

#[tokio::test]
async fn get_ancestors_ignore_barrier_returns_all() {
    let root = Uuid::now_v7();
    let barrier = Uuid::now_v7();
    let child = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![
        make_group(child, "Child", Some(barrier), 0, None),
        make_group(
            barrier,
            "Barrier",
            Some(root),
            -1,
            Some(serde_json::json!({"self_managed": true})),
        ),
        make_group(root, "Root", None, -2, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_ancestors(
            ctx(),
            TenantId(child),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();

    assert_eq!(resp.ancestors.len(), 2);
}

// -- get_descendants tests --

#[tokio::test]
async fn get_descendants_returns_subtree() {
    let root = Uuid::now_v7();
    let c1 = Uuid::now_v7();
    let c2 = Uuid::now_v7();
    let mock = MockRgHierarchy::descendants_only(vec![
        make_group(root, "Root", None, 0, None),
        make_group(c1, "C1", Some(root), 1, None),
        make_group(c2, "C2", Some(root), 1, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_descendants(ctx(), TenantId(root), GetDescendantsOptions::new())
        .await
        .unwrap();

    assert_eq!(resp.tenant.id, TenantId(root));
    assert_eq!(resp.items.len(), 2);
    assert!(resp.page_info.next_cursor.is_none());
}

/// Rows whose type is not a configured tenant type are dropped even when RG
/// returns them (the mock ignores the `type` predicate).
#[tokio::test]
async fn get_descendants_drops_non_tenant_types() {
    let root = Uuid::now_v7();
    let tenant_child = Uuid::now_v7();
    let mut dept = make_group(Uuid::now_v7(), "Dept", Some(root), 1, None);
    dept.code = gts_id!("cf.core.rg.group.v2~x.test._.dept.v1~").to_owned();
    let mock = MockRgHierarchy::descendants_only(vec![
        make_group(root, "Root", None, 0, None),
        dept,
        make_group(tenant_child, "Child", Some(root), 1, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_descendants(ctx(), TenantId(root), GetDescendantsOptions::new())
        .await
        .unwrap();

    let ids: Vec<TenantId> = resp.items.iter().map(|d| d.id).collect();
    assert_eq!(ids, vec![TenantId(tenant_child)]);
}

#[tokio::test]
async fn get_descendants_barrier_excludes_subtree() {
    let root = Uuid::now_v7();
    let normal = Uuid::now_v7();
    let barrier = Uuid::now_v7();
    let behind = Uuid::now_v7();
    let mock = MockRgHierarchy::descendants_only(vec![
        make_group(root, "Root", None, 0, None),
        make_group(normal, "Normal", Some(root), 1, None),
        make_group(
            barrier,
            "Barrier",
            Some(root),
            1,
            Some(serde_json::json!({"self_managed": true})),
        ),
        make_group(behind, "Behind", Some(barrier), 2, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Respect),
        )
        .await
        .unwrap();

    // Only normal should be visible; barrier + behind excluded
    assert_eq!(resp.items.len(), 1);
    assert_eq!(resp.items[0].id, TenantId(normal));
}

#[tokio::test]
async fn get_descendants_status_filter() {
    let root = Uuid::now_v7();
    let active = Uuid::now_v7();
    let suspended = Uuid::now_v7();
    let mock = MockRgHierarchy::descendants_only(vec![
        make_group(root, "Root", None, 0, None),
        make_group(
            active,
            "Active",
            Some(root),
            1,
            Some(serde_json::json!({"status": "active"})),
        ),
        make_group(
            suspended,
            "Suspended",
            Some(root),
            1,
            Some(serde_json::json!({"status": "suspended"})),
        ),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new().with_status([TenantStatus::Active]),
        )
        .await
        .unwrap();

    assert_eq!(resp.items.len(), 1);
    assert_eq!(resp.items[0].id, TenantId(active));
}

/// The status filter selects what is emitted, not what is walked: an active
/// tenant under a suspended one is still returned.
#[tokio::test]
async fn get_descendants_status_filter_does_not_prune() {
    let root = Uuid::now_v7();
    let suspended = Uuid::now_v7();
    let below = Uuid::now_v7();
    let mock = MockRgHierarchy::descendants_only(vec![
        make_group(root, "Root", None, 0, None),
        make_group(
            suspended,
            "Suspended",
            Some(root),
            1,
            Some(serde_json::json!({"status": "suspended"})),
        ),
        make_group(below, "Below", Some(suspended), 2, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new().with_status([TenantStatus::Active]),
        )
        .await
        .unwrap();

    let ids: Vec<TenantId> = resp.items.iter().map(|d| d.id).collect();
    assert_eq!(ids, vec![TenantId(below)]);
}

#[tokio::test]
async fn get_descendants_max_depth() {
    let root = Uuid::now_v7();
    let child = Uuid::now_v7();
    let grandchild = Uuid::now_v7();
    let mock = MockRgHierarchy::descendants_only(vec![
        make_group(root, "Root", None, 0, None),
        make_group(child, "Child", Some(root), 1, None),
        make_group(grandchild, "Grandchild", Some(child), 2, None),
    ]);
    let svc = service_with(mock);

    let resp = svc
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new().with_max_depth(1),
        )
        .await
        .unwrap();

    // Only direct children (depth=1), not grandchild (depth=2)
    assert_eq!(resp.items.len(), 1);
    assert_eq!(resp.items[0].id, TenantId(child));
}

/// A bad page size is refused before resource-group is read.
#[tokio::test]
async fn get_descendants_validates_before_reading() {
    let rg = Arc::new(CapturingRg::default());
    let svc = Service::new(rg.clone(), vec![TENANT_GROUP_TYPE_ID.to_owned()]);

    let result = svc
        .get_descendants(
            ctx(),
            TenantId(Uuid::now_v7()),
            GetDescendantsOptions::new().with_limit(0),
        )
        .await;
    assert!(
        matches!(result, Err(CanonicalError::InvalidArgument { .. })),
        "{result:?}"
    );
    assert!(rg.filters.lock().unwrap().is_empty(), "no RG call");
}

// -- is_ancestor tests --

#[tokio::test]
async fn is_ancestor_self_returns_false() {
    let t1 = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_only(vec![make_group(t1, "T1", None, 0, None)]);
    let svc = service_with(mock);

    let result = svc
        .is_ancestor(ctx(), TenantId(t1), TenantId(t1), IsAncestorOptions::new())
        .await
        .unwrap();
    assert!(!result.is_ancestor, "self is not an ancestor of self");
}

#[tokio::test]
async fn is_ancestor_true_for_parent() {
    let root = Uuid::now_v7();
    let child = Uuid::now_v7();
    // Dispatch by group_id so each lookup sees its own chain — otherwise an
    // existence check for `root` could pass by returning child's depth=0 row.
    let mock = MockRgHierarchy::ancestors_by_id(std::collections::HashMap::from([
        (root, vec![make_group(root, "Root", None, 0, None)]),
        (
            child,
            vec![
                make_group(child, "Child", Some(root), 0, None),
                make_group(root, "Root", None, -1, None),
            ],
        ),
    ]));
    let svc = service_with(mock);

    let result = svc
        .is_ancestor(
            ctx(),
            TenantId(root),
            TenantId(child),
            IsAncestorOptions::new(),
        )
        .await
        .unwrap();
    assert!(result.is_ancestor);
}

#[tokio::test]
async fn is_ancestor_barrier_descendant_returns_false() {
    let root = Uuid::now_v7();
    let barrier_child = Uuid::now_v7();
    // Same dispatch requirement as `is_ancestor_true_for_parent`.
    let mock = MockRgHierarchy::ancestors_by_id(std::collections::HashMap::from([
        (root, vec![make_group(root, "Root", None, 0, None)]),
        (
            barrier_child,
            vec![
                make_group(
                    barrier_child,
                    "Barrier",
                    Some(root),
                    0,
                    Some(serde_json::json!({"self_managed": true})),
                ),
                make_group(root, "Root", None, -1, None),
            ],
        ),
    ]));
    let svc = service_with(mock);

    let result = svc
        .is_ancestor(
            ctx(),
            TenantId(root),
            TenantId(barrier_child),
            IsAncestorOptions::new().with_barrier_mode(BarrierMode::Respect),
        )
        .await
        .unwrap();
    assert!(
        !result.is_ancestor,
        "barrier descendant blocks ancestor claim"
    );
}

/// A missing ancestor is a tenant `NotFound`, not `false`.
#[tokio::test]
async fn is_ancestor_missing_ancestor_is_not_found() {
    let root = Uuid::now_v7();
    let missing = Uuid::now_v7();
    let mock = MockRgHierarchy::ancestors_by_id(std::collections::HashMap::from([(
        root,
        vec![make_group(root, "Root", None, 0, None)],
    )]));
    let svc = service_with(mock);

    for mode in [BarrierMode::Respect, BarrierMode::Ignore] {
        assert_tenant_missing(
            svc.is_ancestor(
                ctx(),
                TenantId(missing),
                TenantId(root),
                IsAncestorOptions::new().with_barrier_mode(mode),
            )
            .await,
            missing,
        );
    }
}

/// Both missing: the ancestor is reported.
#[tokio::test]
async fn is_ancestor_both_missing_reports_the_ancestor() {
    let svc = service_with(MockRgHierarchy::ancestors_by_id(
        std::collections::HashMap::from([(Uuid::now_v7(), vec![])]),
    ));
    let ancestor = Uuid::now_v7();
    let descendant = Uuid::now_v7();

    assert_tenant_missing(
        svc.is_ancestor(
            ctx(),
            TenantId(ancestor),
            TenantId(descendant),
            IsAncestorOptions::new(),
        )
        .await,
        ancestor,
    );
}

// -- RG error handling --

/// Resource-group's error scopes, as its REST layer declares them.
#[toolkit_canonical_errors::resource_error(gts_id!("cf.core.rg.group.v2~"))]
struct Group;
#[toolkit_canonical_errors::resource_error(gts_id!("cf.core.rg.group_membership.v1~"))]
struct Membership;

/// Fails every call with the error its function builds from the anchor id.
struct FailingRg(fn(Uuid) -> CanonicalError);

#[async_trait]
impl PlatformResourceGroupReadApi for FailingRg {
    async fn get_group_descendants(
        &self,
        _ctx: &PlatformSecurityContext,
        group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        Err((self.0)(group_id))
    }

    async fn get_group_ancestors(
        &self,
        _ctx: &PlatformSecurityContext,
        group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        Err((self.0)(group_id))
    }

    async fn list_groups(
        &self,
        _ctx: &PlatformSecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroup>, CanonicalError> {
        Err((self.0)(Uuid::nil()))
    }

    async fn get_group(
        &self,
        _ctx: &PlatformSecurityContext,
        id: Uuid,
    ) -> Result<ResourceGroup, CanonicalError> {
        Err((self.0)(id))
    }

    async fn list_memberships(
        &self,
        _ctx: &PlatformSecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupMembership>, CanonicalError> {
        Err((self.0)(Uuid::nil()))
    }
}

fn failing(make: fn(Uuid) -> CanonicalError) -> Service {
    Service::new(
        Arc::new(FailingRg(make)),
        vec![TENANT_GROUP_TYPE_ID.to_owned()],
    )
}

#[tokio::test]
async fn rg_error_propagates() {
    let svc = failing(|_| CanonicalError::internal("rg backend error").create());
    let err = assert_internal(
        svc.get_tenant(ctx(), TenantId(Uuid::now_v7()), GetTenantOptions::new())
            .await,
    );
    assert!(
        !err.diagnostic()
            .is_some_and(|d| d.contains("rg backend error")),
        "the RG text is not forwarded: {err}"
    );
    assert_internal(
        svc.get_tenants(ctx(), GetTenantsRequest::new([TenantId(Uuid::now_v7())]))
            .await,
    );
    assert_internal(
        svc.get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await,
    );
}

#[tokio::test]
async fn rg_unavailable_is_service_unavailable() {
    let svc = failing(|_| {
        CanonicalError::service_unavailable()
            .with_retry_after_seconds(7)
            .create()
    });
    let result = svc
        .get_ancestors(ctx(), TenantId(Uuid::now_v7()), GetAncestorsOptions::new())
        .await;
    match result {
        Err(err @ CanonicalError::ServiceUnavailable { .. }) => {
            assert_eq!(err.retry_after_seconds(), Some(7));
        }
        other => panic!("expected ServiceUnavailable, got {other:?}"),
    }
    assert!(matches!(
        svc.get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
}

/// RG's `NotFound` of the anchor group is the tenant's `NotFound`; any other
/// `NotFound` (another resource, another id) is `Internal`, never absence.
#[tokio::test]
async fn rg_not_found_of_the_anchor_is_tenant_not_found() {
    let svc = failing(|id| {
        Group::not_found("group not found")
            .with_resource(id.to_string())
            .create()
    });
    let id = Uuid::now_v7();
    assert_tenant_missing(
        svc.get_descendants(ctx(), TenantId(id), GetDescendantsOptions::new())
            .await,
        id,
    );
    assert!(is_tenant_not_found(
        &svc.get_tenant(ctx(), TenantId(id), GetTenantOptions::new())
            .await
            .unwrap_err()
    ));

    let other_id = failing(|_| {
        Group::not_found("group not found")
            .with_resource(Uuid::nil().to_string())
            .create()
    });
    assert_internal(
        other_id
            .get_tenant(ctx(), TenantId(id), GetTenantOptions::new())
            .await,
    );

    let other_resource = failing(|id| {
        Membership::not_found("membership not found")
            .with_resource(id.to_string())
            .create()
    });
    assert_internal(
        other_resource
            .get_tenant(ctx(), TenantId(id), GetTenantOptions::new())
            .await,
    );
}

// ─────────────────────────────────────────────────────────────────────
// Unit tests for `group_matches_filter` — the predicate evaluator the
// mock `list_groups` uses to honour OData filters. Pure logic, sync.
// ─────────────────────────────────────────────────────────────────────

mod group_matches_filter_tests {
    use super::*;

    /// Convenience: build the canonical group with explicit `id`, `parent_id`,
    /// `tenant_id` so each test case can assert which axis matched.
    fn g(id: Uuid, parent_id: Option<Uuid>, tenant_id: Uuid) -> ResourceGroupWithDepth {
        ResourceGroupWithDepth {
            id,
            code: TENANT_GROUP_TYPE_ID.to_owned(),
            name: "g".to_owned(),
            hierarchy: GroupHierarchyWithDepth {
                parent_id,
                tenant_id,
                depth: 0,
            },
            metadata: None,
        }
    }

    fn id_expr(name: &str) -> Expr {
        Expr::Identifier(name.to_owned())
    }

    fn uuid_value(u: Uuid) -> Expr {
        Expr::Value(Value::Uuid(u))
    }

    fn cmp(lhs: Expr, op: CompareOperator, rhs: Expr) -> Expr {
        Expr::Compare(Box::new(lhs), op, Box::new(rhs))
    }

    fn in_(lhs: Expr, vs: Vec<Expr>) -> Expr {
        Expr::In(Box::new(lhs), vs)
    }

    // ── tenant_id ─────────────────────────────────────────────────────

    #[test]
    fn tenant_id_eq_matches_owning_tenant() {
        let t = Uuid::now_v7();
        let other = Uuid::now_v7();
        let group = g(Uuid::now_v7(), None, t);
        assert!(group_matches_filter(
            &group,
            &cmp(id_expr("tenant_id"), CompareOperator::Eq, uuid_value(t))
        ));
        assert!(!group_matches_filter(
            &group,
            &cmp(id_expr("tenant_id"), CompareOperator::Eq, uuid_value(other))
        ));
    }

    #[test]
    fn tenant_id_ne_excludes_owning_tenant() {
        let t = Uuid::now_v7();
        let other = Uuid::now_v7();
        let group = g(Uuid::now_v7(), None, t);
        assert!(!group_matches_filter(
            &group,
            &cmp(id_expr("tenant_id"), CompareOperator::Ne, uuid_value(t))
        ));
        assert!(group_matches_filter(
            &group,
            &cmp(id_expr("tenant_id"), CompareOperator::Ne, uuid_value(other))
        ));
    }

    #[test]
    fn tenant_id_in_matches_when_owning_tenant_is_listed() {
        let t = Uuid::now_v7();
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let group = g(Uuid::now_v7(), None, t);
        assert!(group_matches_filter(
            &group,
            &in_(id_expr("tenant_id"), vec![uuid_value(t), uuid_value(a)])
        ));
        assert!(!group_matches_filter(
            &group,
            &in_(id_expr("tenant_id"), vec![uuid_value(a), uuid_value(b)])
        ));
    }

    // ── id ────────────────────────────────────────────────────────────

    #[test]
    fn id_eq_matches_self_only() {
        let id = Uuid::now_v7();
        let other = Uuid::now_v7();
        let group = g(id, None, Uuid::now_v7());
        assert!(group_matches_filter(
            &group,
            &cmp(id_expr("id"), CompareOperator::Eq, uuid_value(id))
        ));
        assert!(!group_matches_filter(
            &group,
            &cmp(id_expr("id"), CompareOperator::Eq, uuid_value(other))
        ));
    }

    #[test]
    fn id_in_matches_when_self_is_listed() {
        let id = Uuid::now_v7();
        let other = Uuid::now_v7();
        let group = g(id, None, Uuid::now_v7());
        assert!(group_matches_filter(
            &group,
            &in_(id_expr("id"), vec![uuid_value(id), uuid_value(other)])
        ));
        assert!(!group_matches_filter(
            &group,
            &in_(id_expr("id"), vec![uuid_value(other)])
        ));
    }

    // ── hierarchy/parent_id ───────────────────────────────────────────

    #[test]
    fn parent_id_eq_matches_set_parent() {
        let p = Uuid::now_v7();
        let other = Uuid::now_v7();
        let group = g(Uuid::now_v7(), Some(p), Uuid::now_v7());
        assert!(group_matches_filter(
            &group,
            &cmp(
                id_expr("hierarchy/parent_id"),
                CompareOperator::Eq,
                uuid_value(p)
            )
        ));
        assert!(!group_matches_filter(
            &group,
            &cmp(
                id_expr("hierarchy/parent_id"),
                CompareOperator::Eq,
                uuid_value(other)
            )
        ));
    }

    #[test]
    fn parent_id_in_excludes_root_group_with_none_parent() {
        // Root groups have parent_id = None; any non-empty `parent_id in (...)`
        // should not match — the `in` arm short-circuits to `false` when the
        // resolved Option is `None`.
        let p = Uuid::now_v7();
        let root = g(Uuid::now_v7(), None, Uuid::now_v7());
        assert!(!group_matches_filter(
            &root,
            &in_(id_expr("hierarchy/parent_id"), vec![uuid_value(p)])
        ));
    }

    // ── unknown identifier (pass-through) ─────────────────────────────

    #[test]
    fn unknown_identifier_eq_passes_through() {
        // The mock has only one type fixture per test, so `type eq …` and
        // `name eq …` are intentionally treated as no-ops (return true).
        let group = g(Uuid::now_v7(), None, Uuid::now_v7());
        assert!(group_matches_filter(
            &group,
            &cmp(
                id_expr("name"),
                CompareOperator::Eq,
                Expr::Value(Value::String("any".to_owned()))
            )
        ));
        assert!(group_matches_filter(
            &group,
            &cmp(
                id_expr("type"),
                CompareOperator::Eq,
                Expr::Value(Value::String("anything".to_owned()))
            )
        ));
    }

    // ── combinators: And / Or / Not ───────────────────────────────────

    #[test]
    fn and_combines_tenant_id_and_id() {
        let t = Uuid::now_v7();
        let id = Uuid::now_v7();
        let other_t = Uuid::now_v7();
        let group = g(id, None, t);

        // (tenant_id eq t) AND (id eq id) → match
        let both_match = Expr::And(
            Box::new(cmp(
                id_expr("tenant_id"),
                CompareOperator::Eq,
                uuid_value(t),
            )),
            Box::new(cmp(id_expr("id"), CompareOperator::Eq, uuid_value(id))),
        );
        assert!(group_matches_filter(&group, &both_match));

        // (tenant_id eq other_t) AND (id eq id) → no match (tenant_id fails)
        let one_fails = Expr::And(
            Box::new(cmp(
                id_expr("tenant_id"),
                CompareOperator::Eq,
                uuid_value(other_t),
            )),
            Box::new(cmp(id_expr("id"), CompareOperator::Eq, uuid_value(id))),
        );
        assert!(!group_matches_filter(&group, &one_fails));
    }

    #[test]
    fn or_matches_when_either_branch_matches() {
        let t = Uuid::now_v7();
        let id = Uuid::now_v7();
        let unrelated = Uuid::now_v7();
        let group = g(id, None, t);

        // (tenant_id eq unrelated) OR (id eq id) → match (id arm)
        let or_expr = Expr::Or(
            Box::new(cmp(
                id_expr("tenant_id"),
                CompareOperator::Eq,
                uuid_value(unrelated),
            )),
            Box::new(cmp(id_expr("id"), CompareOperator::Eq, uuid_value(id))),
        );
        assert!(group_matches_filter(&group, &or_expr));

        // (tenant_id eq unrelated) OR (id eq unrelated) → no match
        let neither = Expr::Or(
            Box::new(cmp(
                id_expr("tenant_id"),
                CompareOperator::Eq,
                uuid_value(unrelated),
            )),
            Box::new(cmp(
                id_expr("id"),
                CompareOperator::Eq,
                uuid_value(unrelated),
            )),
        );
        assert!(!group_matches_filter(&group, &neither));
    }

    #[test]
    fn not_inverts_the_inner_predicate() {
        let t = Uuid::now_v7();
        let group = g(Uuid::now_v7(), None, t);

        let not_match = Expr::Not(Box::new(cmp(
            id_expr("tenant_id"),
            CompareOperator::Eq,
            uuid_value(t),
        )));
        assert!(!group_matches_filter(&group, &not_match));

        let not_other = Expr::Not(Box::new(cmp(
            id_expr("tenant_id"),
            CompareOperator::Eq,
            uuid_value(Uuid::now_v7()),
        )));
        assert!(group_matches_filter(&group, &not_other));
    }
}

// ─────────────────────────────────────────────────────────────────────
// Integration test for tenant_id filter through the trait surface.
// Verifies the mock `list_groups` actually scopes results when callers
// (e.g. account-management's soft-delete precondition from PR #1746)
// build `ODataQuery::with_filter(tenant_id eq <uuid>)`.
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn list_groups_honours_tenant_id_eq_filter() {
    use resource_group_sdk::api::PlatformResourceGroupReadApi;
    use toolkit_security::PlatformSecurityContext;

    let tenant_a = Uuid::now_v7();
    let tenant_b = Uuid::now_v7();
    let group_a = ResourceGroupWithDepth {
        hierarchy: GroupHierarchyWithDepth {
            parent_id: None,
            tenant_id: tenant_a,
            depth: 0,
        },
        ..make_group(Uuid::now_v7(), "InA", None, 0, None)
    };
    let group_b = ResourceGroupWithDepth {
        hierarchy: GroupHierarchyWithDepth {
            parent_id: None,
            tenant_id: tenant_b,
            depth: 0,
        },
        ..make_group(Uuid::now_v7(), "InB", None, 0, None)
    };
    let mock = MockRgHierarchy::ancestors_only(vec![group_a.clone(), group_b.clone()]);

    // tenant_id eq tenant_a → only group_a is returned.
    let query = ODataQuery::default().with_filter(Expr::Compare(
        Box::new(Expr::Identifier("tenant_id".to_owned())),
        CompareOperator::Eq,
        Box::new(Expr::Value(Value::Uuid(tenant_a))),
    ));
    let page = mock
        .list_groups(&PlatformSecurityContext::outbound_marker(), &query)
        .await
        .unwrap();
    assert_eq!(
        page.items.len(),
        1,
        "only one group should match tenant_id eq tenant_a"
    );
    assert_eq!(page.items[0].id, group_a.id);

    // tenant_id in (tenant_b) → only group_b.
    let query_in = ODataQuery::default().with_filter(Expr::In(
        Box::new(Expr::Identifier("tenant_id".to_owned())),
        vec![Expr::Value(Value::Uuid(tenant_b))],
    ));
    let page = mock
        .list_groups(&PlatformSecurityContext::outbound_marker(), &query_in)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, group_b.id);

    // No filter → both groups (sanity check, ensures the new arm is the
    // only thing gating results).
    let page = mock
        .list_groups(
            &PlatformSecurityContext::outbound_marker(),
            &ODataQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 2);
}

// -- Configured tenant types --

/// Records the `$filter` of every RG call and returns empty pages.
#[derive(Default)]
struct CapturingRg {
    filters: std::sync::Mutex<Vec<Expr>>,
}

impl CapturingRg {
    fn record(&self, query: &ODataQuery) {
        if let Some(f) = query.filter.as_deref() {
            self.filters.lock().unwrap().push(f.clone());
        }
    }

    fn empty_page<T>() -> Page<T> {
        Page {
            items: Vec::new(),
            page_info: PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit: 100,
            },
        }
    }
}

#[async_trait]
impl PlatformResourceGroupReadApi for CapturingRg {
    async fn get_group_descendants(
        &self,
        _ctx: &PlatformSecurityContext,
        _group_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        self.record(query);
        Ok(Self::empty_page())
    }

    async fn get_group_ancestors(
        &self,
        _ctx: &PlatformSecurityContext,
        _group_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        self.record(query);
        Ok(Self::empty_page())
    }

    async fn list_groups(
        &self,
        _ctx: &PlatformSecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroup>, CanonicalError> {
        self.record(query);
        Ok(Self::empty_page())
    }

    async fn get_group(
        &self,
        _ctx: &PlatformSecurityContext,
        _id: Uuid,
    ) -> Result<ResourceGroup, CanonicalError> {
        unimplemented!("CapturingRg records filters only")
    }

    async fn list_memberships(
        &self,
        _ctx: &PlatformSecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupMembership>, CanonicalError> {
        unimplemented!("CapturingRg records filters only")
    }
}

/// Collect every `type in (...)` value list found in `expr`.
fn type_in_values(expr: &Expr, out: &mut Vec<Vec<String>>) {
    match expr {
        Expr::And(l, r) | Expr::Or(l, r) => {
            type_in_values(l, out);
            type_in_values(r, out);
        }
        Expr::Not(inner) => type_in_values(inner, out),
        Expr::In(lhs, values) if matches!(lhs.as_ref(), Expr::Identifier(n) if n == "type") => {
            out.push(
                values
                    .iter()
                    .filter_map(|v| match v {
                        Expr::Value(Value::String(s)) => Some(s.clone()),
                        _ => None,
                    })
                    .collect(),
            );
        }
        _ => {}
    }
}

#[tokio::test]
async fn configured_tenant_types_are_sent_as_type_in_filter() {
    const CUSTOM: &str = gts_id!("cf.core.rg.group.v2~acme.core._.tenant.v1~");
    let tenant_types = vec![CUSTOM.to_owned(), TENANT_GROUP_TYPE_ID.to_owned()];
    let rg = Arc::new(CapturingRg::default());
    let svc = Service::new(rg.clone(), tenant_types.clone());

    let id = TenantId(Uuid::now_v7());
    // RG returns empty pages, so single-tenant lookups end in "not found"
    // and the batch lookup is empty; the emitted filters are what matters.
    assert!(is_tenant_not_found(
        &svc.get_tenant(ctx(), id, GetTenantOptions::new())
            .await
            .unwrap_err()
    ));
    assert!(
        svc.get_tenants(ctx(), GetTenantsRequest::new([id]))
            .await
            .unwrap()
            .tenants
            .is_empty()
    );
    assert!(is_tenant_not_found(
        &svc.get_descendants(ctx(), id, GetDescendantsOptions::new())
            .await
            .unwrap_err()
    ));

    let filters = rg.filters.lock().unwrap().clone();
    assert_eq!(filters.len(), 3, "one filtered RG call per lookup");
    for f in &filters {
        let mut found = Vec::new();
        type_in_values(f, &mut found);
        assert_eq!(found, vec![tenant_types.clone()], "filter: {f:?}");
    }
}

/// One tree read as resource-group reads it: the `type` filter applies, and a
/// page holds `limit` rows, 25 when it is not set and 200 at most.
struct PagingRg {
    /// The subtree of the first row, which is its root.
    rows: Vec<ResourceGroupWithDepth>,
    descendants: std::sync::Mutex<Vec<ODataQuery>>,
    lists: std::sync::Mutex<Vec<ODataQuery>>,
}

impl PagingRg {
    fn new(rows: Vec<ResourceGroupWithDepth>) -> Arc<Self> {
        Arc::new(Self {
            rows,
            descendants: std::sync::Mutex::default(),
            lists: std::sync::Mutex::default(),
        })
    }

    fn page(&self, query: &ODataQuery) -> Page<ResourceGroupWithDepth> {
        let mut types = Vec::new();
        if let Some(filter) = query.filter() {
            type_in_values(filter, &mut types);
        }
        let matching: Vec<_> = self
            .rows
            .iter()
            .filter(|g| types.iter().all(|t| t.contains(&g.code)))
            .filter(|g| query.filter().is_none_or(|f| group_matches_filter(g, f)))
            .collect();
        let offset = query
            .cursor
            .as_ref()
            .map_or(0, |c| c.k[0].parse::<usize>().unwrap());
        let limit = query.limit.unwrap_or(25).min(200);
        let end = offset + usize::try_from(limit).unwrap();
        let next_cursor = (end < matching.len()).then(|| {
            CursorV1 {
                k: vec![end.to_string()],
                o: SortDir::Asc,
                s: "depth".to_owned(),
                f: None,
                d: "fwd".to_owned(),
            }
            .encode()
            .unwrap()
        });
        Page {
            items: matching
                .into_iter()
                .skip(offset)
                .take(end - offset)
                .cloned()
                .collect(),
            page_info: PageInfo {
                next_cursor,
                prev_cursor: None,
                limit,
            },
        }
    }
}

#[async_trait]
impl PlatformResourceGroupReadApi for PagingRg {
    async fn get_group_descendants(
        &self,
        _ctx: &PlatformSecurityContext,
        group_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        assert_eq!(
            group_id, self.rows[0].id,
            "only the root's subtree is modelled"
        );
        self.descendants.lock().unwrap().push(query.clone());
        Ok(self.page(query))
    }

    async fn get_group_ancestors(
        &self,
        _ctx: &PlatformSecurityContext,
        _group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        unimplemented!("PagingRg models descendants")
    }

    async fn list_groups(
        &self,
        _ctx: &PlatformSecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroup>, CanonicalError> {
        self.lists.lock().unwrap().push(query.clone());
        let page = self.page(query);
        Ok(Page {
            items: page
                .items
                .into_iter()
                .map(|g| ResourceGroup {
                    id: g.id,
                    code: g.code,
                    name: g.name,
                    hierarchy: GroupHierarchy {
                        parent_id: g.hierarchy.parent_id,
                        tenant_id: g.hierarchy.tenant_id,
                    },
                    metadata: g.metadata,
                })
                .collect(),
            page_info: page.page_info,
        })
    }

    async fn get_group(
        &self,
        _ctx: &PlatformSecurityContext,
        _id: Uuid,
    ) -> Result<ResourceGroup, CanonicalError> {
        unimplemented!("PagingRg models descendants")
    }

    async fn list_memberships(
        &self,
        _ctx: &PlatformSecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupMembership>, CanonicalError> {
        unimplemented!("PagingRg models descendants")
    }
}

/// Resource-group loads the whole subtree for every page it serves, so
/// descendants are read in full pages of tenants only. Non-tenant groups are
/// read only where a tenant hangs under one, by id.
#[tokio::test]
async fn descendants_read_only_tenants_in_full_pages() {
    let root = Uuid::from_u128(1);
    let folder = Uuid::from_u128(2);
    let inner_folder = Uuid::from_u128(3);
    let nested = Uuid::from_u128(4);
    let folder_type = gts_id!("cf.core.rg.group.v2~x.test._.dept.v1~");
    let non_tenant = |id, parent, depth| {
        let mut group = make_group(id, "Folder", Some(parent), depth, None);
        group.code = folder_type.to_owned();
        group
    };
    let mut rows = vec![
        make_group(root, "Root", None, 0, None),
        non_tenant(folder, root, 1),
        non_tenant(inner_folder, folder, 2),
        make_group(nested, "Nested", Some(inner_folder), 3, None),
    ];
    // Groups of other types that no tenant hangs under.
    rows.extend((1000..1600).map(|n| non_tenant(Uuid::from_u128(n), root, 1)));
    rows.extend((2000..2250).map(|n| make_group(Uuid::from_u128(n), "T", Some(root), 1, None)));
    let rg = PagingRg::new(rows);
    let svc = Service::new(rg.clone(), vec![TENANT_GROUP_TYPE_ID.to_owned()]);

    let page = svc
        .get_descendants(ctx(), TenantId(root), GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(page.items.len(), 251);
    assert!(
        page.items
            .iter()
            .all(|t| t.parent_id == Some(TenantId(root))),
        "the nested tenant hangs off the root, not off its folder"
    );

    let descendants = rg.descendants.lock().unwrap().clone();
    assert_eq!(descendants.len(), 2, "252 tenants, 200 to a page");
    for query in &descendants {
        assert_eq!(query.limit, Some(200));
        let mut types = Vec::new();
        type_in_values(query.filter().expect("a type filter"), &mut types);
        assert_eq!(types, vec![vec![TENANT_GROUP_TYPE_ID.to_owned()]]);
    }
    let lists = rg.lists.lock().unwrap().clone();
    assert_eq!(
        lists.len(),
        2,
        "one read for each folder above the nested tenant"
    );
}

/// Logs carry a fixed reason, never resource-group's text or a raw status.
#[tokio::test]
#[tracing_test::traced_test]
async fn logs_carry_no_resource_group_text_or_raw_status() {
    const SENTINEL: &str = "SENTINEL_7f3a";
    let svc = failing(|_| CanonicalError::internal(SENTINEL).create());
    assert_internal(
        svc.get_tenant(ctx(), TenantId(Uuid::now_v7()), GetTenantOptions::new())
            .await,
    );
    let svc = failing(|_| {
        CanonicalError::service_unavailable()
            .with_detail(SENTINEL)
            .create()
    });
    let err = svc
        .get_tenant(ctx(), TenantId(Uuid::now_v7()), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );

    let root = Uuid::now_v7();
    let child = Uuid::now_v7();
    let bad = make_group(
        child,
        "Bad",
        Some(root),
        0,
        Some(serde_json::json!({ "status": SENTINEL })),
    );
    let mock = MockRgHierarchy {
        ancestors: vec![bad, make_group(root, "Root", None, -1, None)],
        descendants: vec![],
        ancestors_by_id: std::collections::HashMap::new(),
        descendants_by_id: std::collections::HashMap::new(),
    };
    assert_internal(
        service_with(mock)
            .get_tenant(ctx(), TenantId(child), GetTenantOptions::new())
            .await,
    );

    assert!(logs_contain("reason=\"rg_error\""));
    assert!(logs_contain("reason=\"rg_unavailable\""));
    assert!(logs_contain("reason=\"unknown_status\""));
    assert!(!logs_contain(SENTINEL));
}

/// In A → folder D → B → self-managed B1, all three hierarchy methods must agree that A
/// parents B and B1 remains a barrier.
#[tokio::test]
async fn a_tenant_under_a_non_tenant_group_hangs_off_its_nearest_tenant_ancestor() {
    let a = Uuid::from_u128(0xa);
    let d = Uuid::from_u128(0xd);
    let b = Uuid::from_u128(0xb);
    let b1 = Uuid::from_u128(0xb1);
    let mut folder = make_group(d, "D", Some(a), 1, None);
    folder.code = "gts.cf.test.folder.v1~".to_owned();
    let self_managed = Some(serde_json::json!({ "self_managed": true }));
    let mut mock = MockRgHierarchy::ancestors_by_id(std::collections::HashMap::from([
        (
            b,
            vec![
                make_group(b, "B", Some(d), 0, None),
                make_group(a, "A", None, -2, None),
            ],
        ),
        (a, vec![make_group(a, "A", None, 0, None)]),
    ]));
    mock.descendants_by_id = std::collections::HashMap::from([
        (
            a,
            vec![
                make_group(a, "A", None, 0, None),
                folder,
                make_group(b, "B", Some(d), 2, None),
                make_group(b1, "B1", Some(b), 3, self_managed.clone()),
            ],
        ),
        (
            b,
            vec![
                make_group(b, "B", Some(d), 0, None),
                make_group(b1, "B1", Some(b), 1, self_managed),
            ],
        ),
    ]);
    let svc = service_with(mock);

    let page = svc
        .get_descendants(ctx(), TenantId(a), GetDescendantsOptions::new())
        .await
        .unwrap();
    let ids: Vec<TenantId> = page.items.iter().map(|t| t.id).collect();
    assert_eq!(ids, [TenantId(b)], "B1 is a barrier under respect");
    assert_eq!(page.items[0].parent_id, Some(TenantId(a)));

    let page = svc
        .get_descendants(
            ctx(),
            TenantId(a),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();
    let ids: Vec<TenantId> = page.items.iter().map(|t| t.id).collect();
    assert_eq!(ids, [TenantId(b), TenantId(b1)]);

    let page = svc
        .get_descendants(
            ctx(),
            TenantId(a),
            GetDescendantsOptions::new()
                .with_barrier_mode(BarrierMode::Ignore)
                .with_max_depth(1),
        )
        .await
        .unwrap();
    let ids: Vec<TenantId> = page.items.iter().map(|t| t.id).collect();
    assert_eq!(ids, [TenantId(b)], "`max_depth` counts tenants, not groups");

    let anc = svc
        .get_ancestors(ctx(), TenantId(b), GetAncestorsOptions::new())
        .await
        .unwrap();
    assert_eq!(anc.tenant.parent_id, Some(TenantId(a)));
    assert!(
        svc.is_ancestor(ctx(), TenantId(a), TenantId(b), IsAncestorOptions::new())
            .await
            .unwrap()
            .is_ancestor
    );

    // Every projection of B names A, never the folder D.
    let got = svc
        .get_tenant(ctx(), TenantId(b), GetTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(got.tenant.parent_id, Some(TenantId(a)), "get_tenant");
    let got = svc
        .get_tenants(ctx(), GetTenantsRequest::new([TenantId(b), TenantId(b1)]))
        .await
        .unwrap();
    let parents: std::collections::HashMap<TenantId, Option<TenantId>> =
        got.tenants.iter().map(|t| (t.id, t.parent_id)).collect();
    assert_eq!(parents[&TenantId(b)], Some(TenantId(a)), "get_tenants");
    assert_eq!(parents[&TenantId(b1)], Some(TenantId(b)), "get_tenants");
    let got = svc
        .get_descendants(ctx(), TenantId(b), GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(
        got.tenant.parent_id,
        Some(TenantId(a)),
        "the descendants pivot"
    );
}

/// A non-tenant group is not a tenant: descendants of it are a tenant `NotFound`.
#[tokio::test]
async fn descendants_of_a_non_tenant_group_is_not_found() {
    let d = Uuid::from_u128(0xd);
    let mut folder = make_group(d, "D", None, 0, None);
    folder.code = "gts.cf.test.folder.v1~".to_owned();
    let svc = service_with(MockRgHierarchy::descendants_only(vec![folder]));

    let err = svc
        .get_descendants(ctx(), TenantId(d), GetDescendantsOptions::new())
        .await
        .unwrap_err();

    assert_eq!(not_found_tenant_id(&err), Some(TenantId(d)), "{err:?}");
}

// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-04-29 by Constructor Tech

use std::sync::Arc;

use authz_resolver_sdk::models::{Action, Resource, Subject};
use authz_resolver_sdk::{
    EvaluationRequest, EvaluationRequestContext, EvaluationResponse, Predicate, TenantContext,
};
use tenant_resolver_sdk::TenantStatus;
use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use toolkit_canonical_errors::CanonicalError;
use toolkit_gts::gts_id;
use uuid::Uuid;

use crate::domain::service::Service;
use crate::domain::test_support::{empty, knowing, tenant};

// -- Tenant Resolver --

/// A resolver over `root` and its direct `children`, and its service.
fn svc_with(root: Uuid, children: &[Uuid]) -> (Service, Arc<MockTenantResolver>) {
    let mut tenants = vec![tenant(root, None)];
    tenants.extend(children.iter().map(|&child| tenant(child, Some(root))));
    let mock = Arc::new(MockTenantResolver::with_tenants(tenants));
    (Service::new(mock.clone()), mock)
}

fn make_request(tenant_id: Uuid) -> EvaluationRequest {
    // `subject.properties["tenant_id"] = tenant_id` mirrors the PEP-injected
    // home tenant for a caller whose subject tenant equals `root_id`. That
    // matches the original intent of these legacy tests (subject is allowed
    // to see its own tenant's subtree — R6-style).
    let mut subject_props = std::collections::HashMap::default();
    subject_props.insert(
        "tenant_id".to_owned(),
        serde_json::Value::String(tenant_id.to_string()),
    );
    EvaluationRequest {
        subject: Subject {
            id: Uuid::now_v7(),
            subject_type: None,
            properties: subject_props,
        },
        action: Action {
            name: "list".to_owned(),
        },
        resource: Resource {
            resource_type: gts_id!("cf.test.authz.resource.v1~").to_owned(),
            id: None,
            properties: std::collections::HashMap::default(),
        },
        context: EvaluationRequestContext {
            tenant_context: Some(TenantContext {
                root_id: Some(tenant_id),
                ..Default::default()
            }),
            token_scopes: vec![],
            require_constraints: true,
            capabilities: vec![],
            supported_properties: vec![],
            bearer_token: None,
        },
    }
}

fn make_request_no_tenant() -> EvaluationRequest {
    EvaluationRequest {
        subject: Subject {
            id: Uuid::now_v7(),
            subject_type: None,
            properties: std::collections::HashMap::default(),
        },
        action: Action {
            name: "list".to_owned(),
        },
        resource: Resource {
            resource_type: gts_id!("cf.test.authz.resource.v1~").to_owned(),
            id: None,
            properties: std::collections::HashMap::default(),
        },
        context: EvaluationRequestContext {
            tenant_context: None,
            token_scopes: vec![],
            require_constraints: false,
            capabilities: vec![],
            supported_properties: vec![],
            bearer_token: None,
        },
    }
}

// -- Tests --

#[tokio::test]
async fn tenant_subtree_resolved_to_in_predicate() {
    let t1 = Uuid::now_v7();
    let t2 = Uuid::now_v7();
    let (svc, _) = svc_with(t1, &[t2]);
    let resp = svc.evaluate(&make_request(t1)).await.unwrap();

    assert!(resp.decision);
    assert_eq!(resp.context.constraints.len(), 1);
    let preds = &resp.context.constraints[0].predicates;
    assert_eq!(preds.len(), 1);
    assert!(
        matches!(&preds[0], Predicate::In(p) if p.property == "owner_tenant_id"),
        "expected In(owner_tenant_id), got: {preds:?}"
    );
    // Should have both t1 (root) and t2 (descendant)
    if let Predicate::In(p) = &preds[0] {
        assert_eq!(p.values.len(), 2, "root + 1 descendant");
    }
}

#[tokio::test]
async fn barrier_handled_by_tr_only_visible_returned() {
    // Barrier filtering is delegated to TR (BarrierMode::Respect, the
    // default): t_barrier is self-managed, so TR drops it and t_behind from
    // the subtree and they never reach the authz plugin. The plugin must
    // trust that view and return exactly what TR exposed.
    let t1 = Uuid::now_v7();
    let t_normal = Uuid::now_v7();
    let t_barrier = Uuid::now_v7();
    let t_behind = Uuid::now_v7();
    let svc = Service::new(Arc::new(MockTenantResolver::with_tenants(vec![
        tenant(t1, None),
        tenant(t_normal, Some(t1)),
        tenant(t_barrier, Some(t1)).with_self_managed(true),
        tenant(t_behind, Some(t_barrier)),
    ])));
    let resp = svc.evaluate(&make_request(t1)).await.unwrap();

    assert!(resp.decision);
    let preds = &resp.context.constraints[0].predicates;
    if let Predicate::In(p) = &preds[0] {
        let got: std::collections::HashSet<_> = p.values.iter().map(parse_uuid_value).collect();
        let expected: std::collections::HashSet<_> = [t1, t_normal].into_iter().collect();
        assert_eq!(
            got, expected,
            "predicate must contain exactly the tenants TR returned",
        );
        assert!(
            !got.contains(&t_barrier),
            "barrier tenant must be excluded (TR dropped it)",
        );
        assert!(
            !got.contains(&t_behind),
            "behind-barrier tenant must be excluded (TR dropped it)",
        );
    } else {
        panic!("expected In predicate");
    }
}

#[tokio::test]
async fn no_tenant_in_request_denies() {
    let mock = empty();
    let svc = Service::new(mock.clone());
    let resp = svc.evaluate(&make_request_no_tenant()).await.unwrap();
    assert!(!resp.decision, "no tenant -> deny");
    assert_eq!(mock.total_calls(), 0, "denied before any TR call");
}

#[tokio::test]
async fn nil_tenant_denies() {
    let mock = empty();
    let svc = Service::new(mock.clone());
    let resp = svc.evaluate(&make_request(Uuid::default())).await.unwrap();
    assert!(!resp.decision, "nil tenant -> deny");
    assert_eq!(mock.total_calls(), 0, "denied before any TR call");
}

#[tokio::test]
async fn tenant_not_found_denies() {
    let svc = Service::new(empty());
    let resp = svc.evaluate(&make_request(Uuid::now_v7())).await.unwrap();
    assert!(!resp.decision, "tenant not found -> deny (fail-closed)");
}

#[tokio::test]
async fn tr_error_fails_the_evaluation() {
    let subject = Uuid::now_v7();
    let mock = knowing(subject);
    for operation in [Operation::GetDescendants, Operation::IsAncestor] {
        mock.fail(operation, CanonicalError::internal("fail").create());
    }

    let svc = Service::new(mock);
    let err = svc
        .evaluate(&make_request(subject))
        .await
        .expect_err("a TR error fails the evaluation (fail-closed, never a decision)");
    assert!(
        matches!(err, authz_resolver_sdk::AuthZResolverError::Internal(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn group_predicates_from_request_properties() {
    let t1 = Uuid::now_v7();
    let (svc, _) = svc_with(t1, &[]);

    let g1 = Uuid::now_v7();
    let g2 = Uuid::now_v7();
    let mut req = make_request(t1);
    req.context.capabilities = vec![
        authz_resolver_sdk::Capability::GroupMembership,
        authz_resolver_sdk::Capability::GroupHierarchy,
    ];
    req.resource.properties.insert(
        "group_ids".to_owned(),
        serde_json::json!([g1.to_string(), g2.to_string()]),
    );
    req.resource.properties.insert(
        "ancestor_group_ids".to_owned(),
        serde_json::json!([g1.to_string()]),
    );

    let resp = svc.evaluate(&req).await.unwrap();
    assert!(resp.decision);

    let preds = &resp.context.constraints[0].predicates;
    assert_eq!(preds.len(), 3, "In + InGroup + InGroupSubtree");
    assert!(matches!(&preds[0], Predicate::In(_)));
    assert!(matches!(&preds[1], Predicate::InGroup(_)));
    assert!(matches!(&preds[2], Predicate::InGroupSubtree(_)));
}

#[tokio::test]
async fn empty_group_selector_is_denied_instead_of_widened() {
    let tenant_id = Uuid::now_v7();
    let (svc, _) = svc_with(tenant_id, &[]);

    for property in ["group_ids", "ancestor_group_ids"] {
        let mut request = make_request(tenant_id);
        request.context.capabilities = vec![
            authz_resolver_sdk::Capability::GroupMembership,
            authz_resolver_sdk::Capability::GroupHierarchy,
        ];
        request
            .resource
            .properties
            .insert(property.to_owned(), serde_json::json!([]));

        let response = svc.evaluate(&request).await.unwrap();
        assert!(
            !response.decision,
            "an empty {property} selector must match nothing, not tenant-wide scope"
        );
    }
}

#[tokio::test]
async fn unadvertised_group_predicate_is_denied() {
    let tenant_id = Uuid::now_v7();
    let (svc, _) = svc_with(tenant_id, &[]);
    let mut request = make_request(tenant_id);
    request.resource.properties.insert(
        "group_ids".to_owned(),
        serde_json::json!([Uuid::now_v7().to_string()]),
    );

    let response = svc.evaluate(&request).await.unwrap();

    assert!(
        !response.decision,
        "the PDP must not emit an unadvertised native group predicate"
    );
}

// ──────────────────────────────────────────────────────────────────────
// R1–R8 decision matrix tests
// ──────────────────────────────────────────────────────────────────────
//
// Hierarchy used by the R-tests (as in aviator5's review comment on PR #1550):
//
//     r (root)
//     └── t1 (partner)
//         └── t2 (partner)
//             ├── t3 (customer)
//             └── t4 (customer)
//
// The SDK's `MockTenantResolver` answers `get_tenant` (the subject's home
// tenant), `is_ancestor` and `get_descendants` over this shape
// (`crate::domain::test_support::setup_svc`); `get_ancestors` /
// `get_root_tenant` / `get_tenants` are unused by `tr-authz-plugin::evaluate`.
use crate::domain::test_support::{
    failing_descendants, hierarchy, setup_svc, setup_svc_with_mock, setup_svc_with_t3,
};

/// Wrapper around `svc.evaluate(&build_r_request(...)).await.unwrap()` to collapse the
/// 8-line call into a single line per test. Same arguments as `build_r_request`.
async fn evaluate_r(
    svc: &Service,
    subject_tid: Uuid,
    action: &str,
    resource_id: Option<Uuid>,
    owner_tenant_id: Option<Uuid>,
    root_id: Option<Uuid>,
    mode: Option<authz_resolver_sdk::TenantMode>,
) -> EvaluationResponse {
    svc.evaluate(&build_r_request(
        subject_tid,
        action,
        resource_id,
        owner_tenant_id,
        root_id,
        mode,
    ))
    .await
    .unwrap()
}

/// Generic request builder for R-rule tests.
fn build_r_request(
    subject_tid: Uuid,
    action: &str,
    resource_id: Option<Uuid>,
    owner_tenant_id: Option<Uuid>,
    root_id: Option<Uuid>,
    mode: Option<authz_resolver_sdk::TenantMode>,
) -> EvaluationRequest {
    let mut subject_props = std::collections::HashMap::default();
    subject_props.insert(
        "tenant_id".to_owned(),
        serde_json::Value::String(subject_tid.to_string()),
    );
    let mut resource_props = std::collections::HashMap::default();
    if let Some(owner) = owner_tenant_id {
        resource_props.insert(
            "owner_tenant_id".to_owned(),
            serde_json::Value::String(owner.to_string()),
        );
    }
    let tenant_context = if root_id.is_some() || mode.is_some() {
        Some(TenantContext {
            root_id,
            mode: mode.unwrap_or_default(),
            ..Default::default()
        })
    } else {
        None
    };
    EvaluationRequest {
        subject: Subject {
            id: Uuid::now_v7(),
            subject_type: None,
            properties: subject_props,
        },
        action: Action {
            name: action.to_owned(),
        },
        resource: Resource {
            resource_type: gts_id!("cf.test.authz.resource.v1~").to_owned(),
            id: resource_id,
            properties: resource_props,
        },
        context: EvaluationRequestContext {
            tenant_context,
            token_scopes: vec![],
            require_constraints: true,
            capabilities: vec![],
            supported_properties: vec![],
            bearer_token: None,
        },
    }
}

/// Assert that the response is `allow` with a single `In(owner_tenant_id, …)`
/// predicate whose values equal `expected` as a set.
///
/// UUID parsing is strict: a non-string predicate value or a malformed UUID
/// fails the test (rather than being silently dropped) — otherwise tests
/// could pass with bad predicate payloads.
fn assert_allow_in(resp: &EvaluationResponse, expected: &[Uuid]) {
    assert!(resp.decision, "expected allow, got deny");
    let preds = &resp.context.constraints[0].predicates;
    assert_eq!(preds.len(), 1);
    let Predicate::In(p) = &preds[0] else {
        panic!("expected In predicate");
    };
    let got: std::collections::HashSet<_> = p.values.iter().map(parse_uuid_value).collect();
    let want: std::collections::HashSet<_> = expected.iter().copied().collect();
    assert_eq!(got, want, "predicate values mismatch");
}

/// Strict UUID parser for test predicate values. Panics with a descriptive
/// message on non-string values or invalid UUIDs.
fn parse_uuid_value(v: &serde_json::Value) -> Uuid {
    let s = v
        .as_str()
        .unwrap_or_else(|| panic!("expected predicate value to be a string, got: {v:?}"));
    Uuid::parse_str(s).unwrap_or_else(|e| panic!("invalid UUID in predicate values: {s:?} ({e})"))
}

// ── R1: single, root_id, root_only ─────────────────────────────────────
#[tokio::test]
async fn r1_partner_reads_customer_task_root_only() {
    let (svc, [_r, t1, t2, _t3, _t4]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t1,
        "get",
        Some(Uuid::now_v7()),
        Some(t2),
        Some(t2),
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert_allow_in(&resp, &[t2]);
}

#[tokio::test]
async fn r1_deny_when_owner_differs_from_root_id() {
    let (svc, [_r, t1, t2, t3, _t4]) = setup_svc();
    // owner_tenant_id=t3 but root_id=t2 → mismatch → deny.
    let resp = evaluate_r(
        &svc,
        t1,
        "get",
        Some(Uuid::now_v7()),
        Some(t3),
        Some(t2),
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert!(!resp.decision);
}

// ── R2: single, root_id, subtree (default) ─────────────────────────────
#[tokio::test]
async fn r2_partner_reads_task_from_customer_subtree() {
    let (svc, [_r, t1, t2, t3, _t4]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t1,
        "get",
        Some(Uuid::now_v7()),
        Some(t3),
        Some(t2),
        None, // default: Subtree
    )
    .await;
    assert_allow_in(&resp, &[t3]);
}

#[tokio::test]
async fn r2_deny_when_owner_outside_root_subtree() {
    let (svc, [_r, t1, _t2, _t3, _t4]) = setup_svc();
    // subject=t1, root_id=t1, but owner=non-existent → not in t1's subtree.
    let alien = Uuid::now_v7();
    let resp = evaluate_r(
        &svc,
        t1,
        "get",
        Some(Uuid::now_v7()),
        Some(alien),
        Some(t1),
        None,
    )
    .await;
    assert!(!resp.decision);
}

// ── R3: single, no root_id, root_only ─────────────────────────────────
#[tokio::test]
async fn r3_user_reads_own_task_root_only() {
    let (svc, [_r, _t1, _t2, t3, _t4]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t3,
        "get",
        Some(Uuid::now_v7()),
        Some(t3),
        None,
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert_allow_in(&resp, &[t3]);
}

#[tokio::test]
async fn r3_deny_when_owner_differs_from_subject() {
    let (svc, [_r, _t1, _t2, t3, t4]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t3,
        "get",
        Some(Uuid::now_v7()),
        Some(t4),
        None,
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert!(!resp.decision);
}

// ── R4: single, no root_id, subtree (default) ─────────────────────────
#[tokio::test]
async fn r4_partner_reads_task_from_own_subtree() {
    let (svc, [_r, t1, _t2, t3, _t4]) = setup_svc();
    let resp = evaluate_r(&svc, t1, "get", Some(Uuid::now_v7()), Some(t3), None, None).await;
    assert_allow_in(&resp, &[t3]);
}

#[tokio::test]
async fn r4_allow_when_owner_equals_subject_reflexive() {
    let (svc, [_r, t1, _t2, _t3, _t4]) = setup_svc();
    // Reflexive: owner == subject — `is_in_subtree(subject, owner)` short-circuits.
    let resp = evaluate_r(&svc, t1, "get", Some(Uuid::now_v7()), Some(t1), None, None).await;
    assert_allow_in(&resp, &[t1]);
}

#[tokio::test]
async fn r4_deny_when_owner_outside_subject_subtree() {
    let (svc, [_r, _t1, _t2, t3, t4]) = setup_svc();
    // subject=t3, owner=t4 → siblings, neither is ancestor of the other.
    let resp = evaluate_r(&svc, t3, "get", Some(Uuid::now_v7()), Some(t4), None, None).await;
    assert!(!resp.decision);
}

// ── R5: list, root_id, root_only ──────────────────────────────────────
#[tokio::test]
async fn r5_partner_lists_customer_tasks_root_only() {
    let (svc, [_r, t1, t2, _t3, _t4]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t1,
        "list",
        None,
        None,
        Some(t2),
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert_allow_in(&resp, &[t2]);
}

#[tokio::test]
async fn r5_deny_when_subject_cannot_see_root_id() {
    let (svc, [_r, _t1, _t2, t3, t4]) = setup_svc();
    // subject=t3 (customer), root_id=t4 (sibling) → subject not an ancestor of t4.
    let resp = evaluate_r(
        &svc,
        t3,
        "list",
        None,
        None,
        Some(t4),
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert!(!resp.decision);
}

// ── R6: list, root_id, subtree ────────────────────────────────────────
#[tokio::test]
async fn r6_partner_lists_customer_subtree() {
    let (svc, [_r, t1, t2, t3, t4]) = setup_svc();
    let resp = evaluate_r(&svc, t1, "list", None, None, Some(t2), None).await;
    assert_allow_in(&resp, &[t2, t3, t4]);
}

#[tokio::test]
async fn r6_deny_when_subject_cannot_see_root_id() {
    let (svc, [_r, _t1, _t2, t3, t4]) = setup_svc();
    // subject=t3 (customer), root_id=t4 (sibling) → subject not an ancestor of t4 → deny.
    let resp = evaluate_r(&svc, t3, "list", None, None, Some(t4), None).await;
    assert!(!resp.decision);
}

// ── R7: list, no root_id, root_only ───────────────────────────────────
#[tokio::test]
async fn r7_user_lists_own_tasks_root_only() {
    let (svc, [_r, _t1, _t2, t3, _t4]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t3,
        "list",
        None,
        None,
        None,
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert_allow_in(&resp, &[t3]);
}

// ── R8: list, no root_id, subtree ─────────────────────────────────────
#[tokio::test]
async fn r8_partner_lists_own_subtree() {
    let (svc, [_r, t1, t2, t3, t4]) = setup_svc();
    let resp = evaluate_r(&svc, t1, "list", None, None, None, None).await;
    assert_allow_in(&resp, &[t1, t2, t3, t4]);
}

// ── Deleted subject tenant ─────────────────────────────────────────────

fn deny_code(resp: &EvaluationResponse) -> Option<&str> {
    resp.context
        .deny_reason
        .as_ref()
        .map(|reason| reason.error_code.as_str())
}

#[tokio::test]
async fn a_deleted_subject_tenant_is_denied_even_in_its_own_tenant() {
    let (svc, [_r, t1, _t2, t3, _t4]) = setup_svc_with_t3(TenantStatus::Deleted);
    let root_only = Some(authz_resolver_sdk::TenantMode::RootOnly);
    // R7 and R3 allow the own tenant without asking TR; R5 reflexively.
    for resp in [
        evaluate_r(&svc, t3, "list", None, None, None, root_only.clone()).await,
        evaluate_r(
            &svc,
            t3,
            "get",
            Some(Uuid::now_v7()),
            Some(t3),
            None,
            root_only.clone(),
        )
        .await,
        evaluate_r(&svc, t3, "create", None, None, Some(t3), root_only.clone()).await,
    ] {
        assert!(!resp.decision);
        assert_eq!(
            deny_code(&resp),
            Some(authz_resolver_sdk::DenyReason::INSUFFICIENT_PERMISSIONS)
        );
    }
    // Only the subject's own tenant counts: an active ancestor still reaches it.
    let resp = evaluate_r(&svc, t1, "list", None, None, Some(t3), root_only).await;
    assert_allow_in(&resp, &[t3]);
}

#[tokio::test]
async fn a_suspended_subject_tenant_is_not_denied() {
    let (svc, [_r, _t1, _t2, t3, _t4]) = setup_svc_with_t3(TenantStatus::Suspended);
    let resp = evaluate_r(
        &svc,
        t3,
        "list",
        None,
        None,
        None,
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert_allow_in(&resp, &[t3]);
}

/// A subject whose tenant TR does not know (hard-deleted after retention, or
/// never registered) is denied even in its own tenant, which the rules would
/// otherwise allow without a tree walk.
#[tokio::test]
async fn an_unknown_subject_tenant_is_denied_even_in_its_own_tenant() {
    let (svc, [_r, _t1, _t2, t3, _t4]) = setup_svc();
    let unknown = Uuid::now_v7();
    let root_only = Some(authz_resolver_sdk::TenantMode::RootOnly);
    let own = evaluate_r(&svc, unknown, "list", None, None, None, root_only.clone()).await;
    assert_eq!(
        deny_code(&own),
        Some(authz_resolver_sdk::DenyReason::INSUFFICIENT_PERMISSIONS)
    );
    let other = evaluate_r(&svc, unknown, "list", None, None, Some(t3), root_only).await;
    assert_eq!(
        deny_code(&other),
        Some(authz_resolver_sdk::DenyReason::INSUFFICIENT_PERMISSIONS)
    );
}

#[tokio::test]
async fn a_tr_outage_on_the_subject_tenant_fails_the_evaluation() {
    let (svc, mock, [_r, _t1, _t2, t3, _t4]) = setup_svc_with_mock();
    mock.fail(
        Operation::GetTenant,
        CanonicalError::service_unavailable()
            .with_detail("simulated TR outage")
            .create(),
    );
    let err = svc
        .evaluate(&build_r_request(
            t3,
            "list",
            None,
            None,
            None,
            Some(authz_resolver_sdk::TenantMode::RootOnly),
        ))
        .await
        .expect_err("a TR outage is not a decision");
    assert!(
        matches!(
            err,
            authz_resolver_sdk::AuthZResolverError::ServiceUnavailable(_)
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_rejected_worker_credential_fails_evaluation_as_unavailable() {
    let (svc, mock, [root, ..]) = setup_svc_with_mock();
    mock.fail(
        Operation::GetTenant,
        CanonicalError::unauthenticated()
            .with_reason("TENANT_RESOLVER_CALL_UNAUTHENTICATED")
            .create(),
    );
    let err = svc
        .evaluate(&build_r_request(root, "list", None, None, None, None))
        .await
        .expect_err("a rejected workload credential cannot yield a decision");
    assert!(matches!(
        err,
        authz_resolver_sdk::AuthZResolverError::ServiceUnavailable(msg) if msg.contains("AuthZ worker")
    ));
}

#[tokio::test]
async fn r8_tr_error_fails_the_evaluation() {
    // Dedicated R8 fail-path: a `get_descendants(subject)` TR failure is a
    // technical failure, not a decision: the evaluation fails (never allows).
    let subject_tenant = Uuid::now_v7();
    let svc = Service::new(failing_descendants(subject_tenant));
    let err = svc
        .evaluate(&build_r_request(
            subject_tenant,
            "list",
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(err, authz_resolver_sdk::AuthZResolverError::Internal(_)),
        "{err:?}"
    );
}

// ── Fail-closed: single-resource missing owner_tenant_id ───────────────
#[tokio::test]
async fn single_resource_missing_owner_tenant_id_denies() {
    let (svc, [_r, t1, _t2, _t3, _t4]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t1,
        "get",
        Some(Uuid::now_v7()),
        None, // missing owner_tenant_id in properties
        None,
        None,
    )
    .await;
    assert!(!resp.decision);
}

#[tokio::test]
async fn unscoped_capability_check_does_not_emit_unsupported_owner_predicates() {
    let tenant = Uuid::now_v7();
    let (svc, _) = svc_with(tenant, &[]);
    let mut request = make_request(tenant);
    request.action.name = "create".to_owned();
    request.context.require_constraints = false;
    request.context.supported_properties.clear();
    let result = svc.evaluate(&request).await.unwrap();
    assert!(result.decision);
    assert!(result.context.constraints.is_empty());

    request.action.name = "list".to_owned();
    let list = svc.evaluate(&request).await.unwrap();
    assert!(list.decision);
    assert!(
        !list.context.constraints.is_empty(),
        "a list with the same flags keeps its row fence"
    );

    request.action.name = "create".to_owned();
    request.context.supported_properties = vec!["owner_tenant_id".to_owned()];
    let scoped = svc.evaluate(&request).await.unwrap();
    assert!(scoped.decision);
    assert!(
        !scoped.context.constraints.is_empty(),
        "tenant scope must remain constrained"
    );
}

#[tokio::test]
async fn a_single_resource_request_keeps_its_constraints_on_an_unconstrained_check() {
    let tenant = Uuid::now_v7();
    let (svc, _) = svc_with(tenant, &[]);
    let mut request = make_request(tenant);
    request.action.name = "get".to_owned();
    request.resource.id = Some(Uuid::now_v7());
    request.resource.properties.insert(
        "owner_tenant_id".to_owned(),
        serde_json::Value::String(tenant.to_string()),
    );
    request.context.require_constraints = false;
    request.context.supported_properties.clear();

    let response = svc.evaluate(&request).await.unwrap();
    assert!(response.decision);
    assert!(
        !response.context.constraints.is_empty(),
        "a single-resource request keeps its owner predicate"
    );
}

#[tokio::test]
async fn a_group_selector_keeps_its_constraints_on_an_unconstrained_check() {
    let tenant = Uuid::now_v7();
    let (svc, _) = svc_with(tenant, &[]);
    let in_group: fn(&Predicate) -> bool = |p| matches!(p, Predicate::InGroup(_));
    let in_subtree: fn(&Predicate) -> bool = |p| matches!(p, Predicate::InGroupSubtree(_));
    for (property, is_expected) in [("group_ids", in_group), ("ancestor_group_ids", in_subtree)] {
        let mut request = make_request(tenant);
        request.action.name = "create".to_owned();
        request.context.require_constraints = false;
        request.context.supported_properties.clear();
        request.context.capabilities = vec![
            authz_resolver_sdk::Capability::GroupMembership,
            authz_resolver_sdk::Capability::GroupHierarchy,
        ];
        request.resource.properties.insert(
            property.to_owned(),
            serde_json::json!([Uuid::now_v7().to_string()]),
        );

        let response = svc.evaluate(&request).await.unwrap();
        assert!(response.decision, "{property}: allowed");
        let predicates = &response
            .context
            .constraints
            .first()
            .unwrap_or_else(|| panic!("{property}: the group constraint survives"))
            .predicates;
        assert!(
            predicates.iter().any(is_expected),
            "{property}: its group predicate survives"
        );
    }
}

#[tokio::test]
async fn unscoped_capability_check_still_denies_missing_tenant() {
    let svc = Service::new(empty());
    let mut request = make_request_no_tenant();
    request.context.require_constraints = false;
    assert!(!svc.evaluate(&request).await.unwrap().decision);
}

#[tokio::test]
async fn r1_denies_a_subject_that_is_not_an_ancestor_of_the_root() {
    let (svc, [_, _, t2, t3, _]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t3,
        "get",
        Some(Uuid::now_v7()),
        Some(t2),
        Some(t2),
        Some(authz_resolver_sdk::TenantMode::RootOnly),
    )
    .await;
    assert!(!resp.decision);
    assert_eq!(
        resp.context.deny_reason.unwrap().error_code,
        authz_resolver_sdk::DenyReason::INSUFFICIENT_PERMISSIONS
    );
}

#[tokio::test]
async fn r2_denies_a_subject_that_is_not_an_ancestor_of_the_root() {
    let (svc, [_, _, t2, t3, t4]) = setup_svc();
    let resp = evaluate_r(
        &svc,
        t4,
        "get",
        Some(Uuid::now_v7()),
        Some(t3),
        Some(t2),
        Some(authz_resolver_sdk::TenantMode::Subtree),
    )
    .await;
    assert!(!resp.decision);
    assert_eq!(
        resp.context.deny_reason.unwrap().error_code,
        authz_resolver_sdk::DenyReason::INSUFFICIENT_PERMISSIONS
    );
}

#[tokio::test]
async fn an_unavailable_tenant_resolver_is_service_unavailable_not_a_denial() {
    let (subject, root) = (Uuid::now_v7(), Uuid::now_v7());
    // The subject's tenant is known, but `is_ancestor` reports the Tenant
    // Resolver unavailable.
    let mock = knowing(subject);
    mock.fail(
        Operation::IsAncestor,
        CanonicalError::service_unavailable()
            .with_detail("tenant resolver down")
            .create(),
    );
    let svc = Service::new(mock);
    let err = svc
        .evaluate(&build_r_request(
            subject,
            "get",
            Some(Uuid::now_v7()),
            Some(root),
            Some(root),
            Some(authz_resolver_sdk::TenantMode::RootOnly),
        ))
        .await
        .expect_err("a technical failure is never a decision");
    assert!(
        matches!(&err, authz_resolver_sdk::AuthZResolverError::ServiceUnavailable(msg) if msg.contains("is_ancestor")),
        "{err:?}"
    );
}

// ── Paging ─────────────────────────────────────────────────────────────

/// R8 drains every page of the subject's subtree: the same decision whether
/// the resolver answers it in one page or in several.
#[tokio::test]
async fn r8_gives_the_same_decision_over_a_paged_subtree() {
    let (tenants, [_r, t1, t2, t3, t4]) = hierarchy();
    let one_page = Arc::new(MockTenantResolver::with_tenants(tenants.clone()));
    let paged = Arc::new(MockTenantResolver::with_tenants(tenants));
    // t1 has three descendants: two pages of at most two.
    paged.set_page_size(2);

    let single = evaluate_r(
        &Service::new(one_page.clone()),
        t1,
        "list",
        None,
        None,
        None,
        None,
    )
    .await;
    let drained = evaluate_r(
        &Service::new(paged.clone()),
        t1,
        "list",
        None,
        None,
        None,
        None,
    )
    .await;

    assert_eq!(one_page.calls(Operation::GetDescendants), 1);
    assert_eq!(
        paged.calls(Operation::GetDescendants),
        2,
        "the subtree was read in two pages"
    );
    assert_allow_in(&drained, &[t1, t2, t3, t4]);
    assert_eq!(
        serde_json::to_value(&single).unwrap(),
        serde_json::to_value(&drained).unwrap(),
        "the same decision and constraints"
    );
}

/// A failure on the second page fails the evaluation: a partial subtree is
/// never turned into a narrower permit.
#[tokio::test]
async fn a_failure_on_a_later_page_fails_the_evaluation() {
    let (svc, mock, [_r, t1, ..]) = setup_svc_with_mock();
    mock.set_page_size(2);
    mock.fail_call(
        Operation::GetDescendants,
        2,
        CanonicalError::internal("page two").create(),
    );

    let err = svc
        .evaluate(&build_r_request(t1, "list", None, None, None, None))
        .await
        .expect_err("a technical failure is never a decision");
    assert!(
        matches!(err, authz_resolver_sdk::AuthZResolverError::Internal(_)),
        "{err:?}"
    );
}

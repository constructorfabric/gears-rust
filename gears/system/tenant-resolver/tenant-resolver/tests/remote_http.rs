//! The dedicated resolver over HTTP, reached the way a consumer gear reaches it: the stock
//! `#[toolkit::consumes]` wiring, the directory, the platform plane (tenant-resolver DESIGN
//! §3.8, §4.3).
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod remote_fixture;

use std::sync::Arc;

use remote_fixture::{
    Credentials, Directory, INTERNAL_TOKEN, consumer, dedicated, generic_404, get, post, tid, tree,
};
use serde_json::json;
use tenant_resolver_sdk::testing::TenantTree;
use tenant_resolver_sdk::{
    BarrierMode, DescendantsCursor, GetAncestorsOptions, GetDescendantsOptions,
    GetRootTenantOptions, GetTenantOptions, GetTenantsRequest, IsAncestorOptions,
    MAX_GET_TENANTS_IDS, TenantInfo, TenantStatus, is_tenant_not_found,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_consumer_gear_reads_every_operation_through_the_directory() {
    let directory = Arc::new(Directory::default());
    let _resolver = dedicated(Arc::new(tree(1)), &directory).await;
    let consumer = consumer(&directory).await;
    let api = &consumer.api;
    let local = tree(1);

    assert_eq!(
        api.get_tenant(ctx(), tid(2), GetTenantOptions::new())
            .await
            .unwrap(),
        local.get_tenant(tid(2)).unwrap()
    );
    assert_eq!(
        api.get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await
            .unwrap(),
        local.get_root_tenant().unwrap()
    );
    let lookup =
        GetTenantsRequest::new(vec![tid(4), tid(9), tid(2)]).with_status([TenantStatus::Active]);
    assert_eq!(
        api.get_tenants(ctx(), lookup.clone()).await.unwrap(),
        local.get_tenants(&lookup).unwrap()
    );
    let ancestors = GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore);
    assert_eq!(
        api.get_ancestors(ctx(), tid(3), ancestors.clone())
            .await
            .unwrap(),
        local.get_ancestors(tid(3), &ancestors).unwrap()
    );
    let descendants = GetDescendantsOptions::new().with_limit(2);
    assert_eq!(
        api.get_descendants(ctx(), tid(1), descendants.clone())
            .await
            .unwrap(),
        local.get_descendants(tid(1), &descendants).unwrap()
    );
    assert_eq!(
        api.is_ancestor(ctx(), tid(1), tid(3), IsAncestorOptions::new())
            .await
            .unwrap(),
        local
            .is_ancestor(tid(1), tid(3), &IsAncestorOptions::new())
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_tenant_is_absence_in_every_position() {
    let directory = Arc::new(Directory::default());
    let _resolver = dedicated(Arc::new(tree(1)), &directory).await;
    let consumer = consumer(&directory).await;
    let api = &consumer.api;
    let missing = tid(99);

    let errors = [
        api.get_tenant(ctx(), missing, GetTenantOptions::new())
            .await
            .unwrap_err(),
        api.get_ancestors(ctx(), missing, GetAncestorsOptions::new())
            .await
            .unwrap_err(),
        api.get_descendants(ctx(), missing, GetDescendantsOptions::new())
            .await
            .unwrap_err(),
        api.is_ancestor(ctx(), missing, tid(1), IsAncestorOptions::new())
            .await
            .unwrap_err(),
        api.is_ancestor(ctx(), tid(1), missing, IsAncestorOptions::new())
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(is_tenant_not_found(&err), "{err:?}");
        assert_eq!(
            tenant_resolver_sdk::error::not_found_tenant_id(&err),
            Some(missing)
        );
    }
}

/// A reachable endpoint answering a bare `404` is not the resolver saying "no such
/// tenant": it is unavailable, never absence.
#[tokio::test(flavor = "multi_thread")]
async fn a_generic_404_is_not_absence() {
    let directory = Arc::new(Directory::default());
    directory.list(&generic_404().await);
    let consumer = consumer(&directory).await;
    let api = &consumer.api;

    let err = api
        .get_tenant(ctx(), tid(1), GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(!is_tenant_not_found(&err), "{err:?}");
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn out_of_bounds_requests_are_invalid_arguments() {
    let directory = Arc::new(Directory::default());
    let _resolver = dedicated(Arc::new(tree(1)), &directory).await;
    let consumer = consumer(&directory).await;
    let api = &consumer.api;

    let too_many = GetTenantsRequest::new(
        (0..=MAX_GET_TENANTS_IDS as u128)
            .map(tid)
            .collect::<Vec<_>>(),
    );
    let err = api.get_tenants(ctx(), too_many).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
    for options in [
        GetDescendantsOptions::new().with_limit(0),
        GetDescendantsOptions::new().with_cursor(DescendantsCursor::from_token("garbage")),
    ] {
        let err = api
            .get_descendants(ctx(), tid(1), options)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CanonicalError::InvalidArgument { .. }),
            "{err:?}"
        );
    }
}

/// What the clients refuse before sending, the server refuses as well.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_refuses_bad_requests_with_400_problems() {
    let directory = Arc::new(Directory::default());
    let resolver = dedicated(Arc::new(tree(1)), &directory).await;
    let token = Credentials::Token(INTERNAL_TOKEN);
    let root = tid(1);

    for path in [
        format!("/tenants/{root}/descendants?limit=0"),
        format!("/tenants/{root}/descendants?cursor=garbage"),
    ] {
        let reply = get(resolver.base_url(), &path, token).await;
        assert!(reply.is_problem(400), "{path}: {}", reply.status);
    }
    // A path id that is not a UUID is refused by the toolkit's path extractor
    // before the operation: a `400` Problem, typed `about:blank` on `main`.
    let reply = get(resolver.base_url(), "/tenants/not-a-uuid", token).await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        reply.content_type.as_deref(),
        Some("application/problem+json")
    );
    let too_many: Vec<_> = (0..=MAX_GET_TENANTS_IDS as u128).map(tid).collect();
    let reply = post(
        resolver.base_url(),
        "/tenants/lookup",
        token,
        &json!({ "ids": too_many }),
    )
    .await;
    assert!(reply.is_problem(400), "{}", reply.status);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_resolver_in_the_directory_is_unavailable() {
    let directory = Arc::new(Directory::default());
    let consumer = consumer(&directory).await;
    let api = &consumer.api;

    let err = api
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();

    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

/// The routes are platform-authenticated: a request without the workload token, with
/// a bad one, or with both planes' credentials is `401`; the token alone is served.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_workload_token_is_served() {
    let directory = Arc::new(Directory::default());
    let resolver = dedicated(Arc::new(tree(1)), &directory).await;
    let path = "/root-tenant";

    let served = get(
        resolver.base_url(),
        path,
        Credentials::Token(INTERNAL_TOKEN),
    )
    .await;
    assert_eq!(served.status, 200);
    assert_eq!(served.cache_control.as_deref(), Some("no-store"));

    // A bearer is dropped unvalidated on a platform route, so it counts as no
    // credential at all.
    for (credentials, reason) in [
        (Credentials::None, "MISSING_INTERNAL_TOKEN"),
        (
            Credentials::Bearer("a-user-token"),
            "MISSING_INTERNAL_TOKEN",
        ),
        (Credentials::Token("not-the-token"), "INTERNAL_AUTH_FAILED"),
        (Credentials::Token(" "), "INVALID_INTERNAL_TOKEN"),
        (
            Credentials::Both(INTERNAL_TOKEN, "a-user-token"),
            "MIXED_CREDENTIALS",
        ),
    ] {
        let reply = get(resolver.base_url(), path, credentials).await;
        assert!(
            reply.is_problem(401),
            "{}: {}",
            credentials.name(),
            reply.status
        );
        assert_eq!(reply.reason(), Some(reason), "{}", credentials.name());
        assert!(
            !reply.mentions(&tid(1).to_string()),
            "{}",
            credentials.name()
        );
    }
}

/// The barrier crossing (tenant-resolver DESIGN §4.3) is a platform-plane read: without the
/// workload token it is refused like any other route; with it, `barrier_mode=ignore`
/// reads through a self-managed tenant, exactly as the local tree does.
#[tokio::test(flavor = "multi_thread")]
async fn crossing_a_barrier_takes_the_workload_token() {
    let barrier = TenantTree::new([
        TenantInfo::new(tid(1), "root", TenantStatus::Active),
        TenantInfo::new(tid(2), "self-managed", TenantStatus::Active)
            .with_parent_id(tid(1))
            .with_self_managed(true),
        TenantInfo::new(tid(3), "leaf", TenantStatus::Active).with_parent_id(tid(2)),
    ]);
    let directory = Arc::new(Directory::default());
    let resolver = dedicated(Arc::new(barrier.clone()), &directory).await;
    let path = format!("/tenants/{}/ancestors?barrier_mode=ignore", tid(3));

    let refused = get(resolver.base_url(), &path, Credentials::None).await;
    assert!(refused.is_problem(401), "{}", refused.status);
    assert_eq!(refused.reason(), Some("MISSING_INTERNAL_TOKEN"));
    assert!(!refused.mentions(&tid(1).to_string()));

    let crossed = get(
        resolver.base_url(),
        &path,
        Credentials::Token(INTERNAL_TOKEN),
    )
    .await;
    assert_eq!(crossed.status, 200);
    let ignore = GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore);
    let expected = barrier.get_ancestors(tid(3), &ignore).unwrap();
    assert_eq!(crossed.body, Some(serde_json::to_value(&expected).unwrap()));
    assert!(
        crossed.mentions(&tid(1).to_string()),
        "the root, past the barrier"
    );

    let respected = get(
        resolver.base_url(),
        &format!("/tenants/{}/ancestors", tid(3)),
        Credentials::Token(INTERNAL_TOKEN),
    )
    .await;
    let expected = barrier
        .get_ancestors(tid(3), &GetAncestorsOptions::new())
        .unwrap();
    assert_eq!(
        respected.body,
        Some(serde_json::to_value(&expected).unwrap())
    );
    assert_ne!(
        respected.body, crossed.body,
        "respecting the barrier stops at it"
    );
}

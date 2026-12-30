//! REST round trip: the generated routes on an ephemeral axum server, called
//! through the sanitized fixed-endpoint client.

#![cfg(all(
    feature = "rest-client",
    feature = "rest-server",
    feature = "test-util"
))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use axum::Router;
use futures_util::TryStreamExt;
use tenant_resolver_sdk::testing::{MockTenantResolver, Operation, TenantTree};
use tenant_resolver_sdk::{
    BarrierMode, DescendantsCursor, GetAncestorsOptions, GetDescendantsOptions,
    GetRootTenantOptions, GetTenantOptions, GetTenantsRequest, IsAncestorRequest,
    MAX_GET_TENANTS_IDS, PlatformTenantResolverApi, PlatformTenantResolverApiExt,
    PlatformTenantResolverApiRestClient, TenantId, TenantInfo, TenantStatus, is_tenant_not_found,
    register_platform_tenant_resolver_api_rest_routes, tenant_not_found,
};
use toolkit::api::OpenApiRegistryImpl;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

/// Text a backend might put in an error: must never reach the caller.
const SECRET: &str = "backend-secret-detail";

fn tid(n: u128) -> TenantId {
    TenantId(Uuid::from_u128(n))
}

/// root 1 → { 2 (suspended) → 4, 3 (self-managed) → 5 }.
fn tenants() -> Vec<TenantInfo> {
    vec![
        TenantInfo::new(tid(1), "root", TenantStatus::Active),
        TenantInfo::new(tid(2), "two", TenantStatus::Suspended).with_parent_id(tid(1)),
        TenantInfo::new(tid(3), "three", TenantStatus::Active)
            .with_parent_id(tid(1))
            .with_self_managed(true),
        TenantInfo::new(tid(4), "four", TenantStatus::Active).with_parent_id(tid(2)),
        TenantInfo::new(tid(5), "five", TenantStatus::Active).with_parent_id(tid(3)),
    ]
}

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

/// Serves `router` on an ephemeral port and returns its base URL.
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

/// The routes over `service`, every request carrying the platform marker the
/// auth middleware would set.
async fn client_for(
    service: Arc<dyn PlatformTenantResolverApi>,
) -> PlatformTenantResolverApiRestClient {
    let secctx = axum::middleware::from_fn(
        |mut req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(ctx());
            next.run(req).await
        },
    );
    let openapi = OpenApiRegistryImpl::new();
    let router =
        register_platform_tenant_resolver_api_rest_routes(Router::new(), &openapi, service)
            .layer(secctx);
    PlatformTenantResolverApiRestClient::new(ClientConfig::new(serve(router).await)).unwrap()
}

#[tokio::test]
async fn many_tenants_splits_distinct_ids_and_filters_every_batch() {
    let mut known = tenants();
    known.push(TenantInfo::new(tid(6), "six", TenantStatus::Deleted));
    let api = Arc::new(MockTenantResolver::with_tenants(known));
    let client = client_for(api.clone()).await;
    let mut ids = vec![tid(1), tid(2)];
    ids.extend((0..MAX_GET_TENANTS_IDS - 2).map(|i| tid(i as u128 + 10)));
    // Repeat an id across the boundary and include a deleted tenant in the last batch.
    ids.extend([tid(1), tid(3), tid(6)]);
    let req = GetTenantsRequest::new(ids).with_status([TenantStatus::Active]);
    let found = client
        .get_many_tenants(ctx(), req)
        .try_concat()
        .await
        .unwrap();
    let mut actual: Vec<_> = found.iter().map(|t| t.id).collect();
    actual.sort_unstable();
    assert_eq!(actual, [tid(1), tid(3)]);
    assert_eq!(api.calls(Operation::GetTenants), 2);
}

#[tokio::test]
async fn every_operation_crosses_the_rest_boundary_unchanged() {
    let tree = TenantTree::new(tenants());
    let client = client_for(Arc::new(MockTenantResolver::with_tenants(tenants()))).await;

    assert_eq!(
        client
            .get_tenant(ctx(), tid(2), GetTenantOptions::new())
            .await
            .unwrap(),
        tree.get_tenant(tid(2)).unwrap()
    );
    assert_eq!(
        client
            .get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await
            .unwrap(),
        tree.get_root_tenant().unwrap()
    );
    let lookup =
        GetTenantsRequest::new(vec![tid(4), tid(9), tid(2)]).with_status([TenantStatus::Active]);
    assert_eq!(
        client.get_tenants(ctx(), lookup.clone()).await.unwrap(),
        tree.get_tenants(&lookup).unwrap()
    );
    for mode in [BarrierMode::Respect, BarrierMode::Ignore] {
        let ancestors = GetAncestorsOptions::new().with_barrier_mode(mode);
        assert_eq!(
            client
                .get_ancestors(ctx(), tid(5), ancestors.clone())
                .await
                .unwrap(),
            tree.get_ancestors(tid(5), &ancestors).unwrap()
        );
        let descendants = GetDescendantsOptions::new()
            .with_barrier_mode(mode)
            .with_status([TenantStatus::Active])
            .with_max_depth(2);
        assert_eq!(
            client
                .get_descendants(ctx(), tid(1), descendants.clone())
                .await
                .unwrap(),
            tree.get_descendants(tid(1), &descendants).unwrap()
        );
        let is_ancestor = IsAncestorRequest::new(tid(1), tid(5)).with_barrier_mode(mode);
        assert_eq!(
            client
                .is_ancestor(ctx(), is_ancestor.clone())
                .await
                .unwrap(),
            tree.is_ancestor(&is_ancestor).unwrap()
        );
    }
}

#[tokio::test]
async fn a_subtree_pages_to_the_end_through_the_cursor() {
    let client = client_for(Arc::new(MockTenantResolver::with_tenants(tenants()))).await;
    let options = GetDescendantsOptions::new()
        .with_barrier_mode(BarrierMode::Ignore)
        .with_limit(1);

    let mut seen = Vec::new();
    let mut page = client
        .get_descendants(ctx(), tid(1), options.clone())
        .await
        .unwrap();
    loop {
        seen.extend(page.items.iter().map(|t| t.id));
        let Some(cursor) = page.page_info.next_cursor.clone() else {
            break;
        };
        page = client
            .get_descendants(ctx(), tid(1), options.clone().with_cursor(cursor))
            .await
            .unwrap();
    }
    assert_eq!(seen, vec![tid(2), tid(4), tid(3), tid(5)]);
}

#[tokio::test]
async fn a_missing_tenant_is_a_tenant_not_found_in_every_position() {
    let client = client_for(Arc::new(MockTenantResolver::with_tenants(tenants()))).await;
    let missing = tid(99);

    let errors = [
        client
            .get_tenant(ctx(), missing, GetTenantOptions::new())
            .await
            .unwrap_err(),
        client
            .get_ancestors(ctx(), missing, GetAncestorsOptions::new())
            .await
            .unwrap_err(),
        client
            .get_descendants(ctx(), missing, GetDescendantsOptions::new())
            .await
            .unwrap_err(),
        client
            .is_ancestor(ctx(), IsAncestorRequest::new(missing, tid(1)))
            .await
            .unwrap_err(),
        client
            .is_ancestor(ctx(), IsAncestorRequest::new(tid(1), missing))
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(is_tenant_not_found(&err), "{err:?}");
        assert_eq!(err.resource_name(), Some(missing.to_string().as_str()));
    }
}

/// An out-of-bounds request is refused before it is sent, with exactly the
/// error (category and reason) the resolver gives in process.
#[tokio::test]
async fn out_of_bounds_requests_fail_as_in_process_without_a_call() {
    let tree = TenantTree::new(tenants());
    let mock = Arc::new(MockTenantResolver::with_tenants(tenants()));
    let client = client_for(Arc::clone(&mock) as Arc<dyn PlatformTenantResolverApi>).await;

    let too_many = GetTenantsRequest::new(
        (0..=MAX_GET_TENANTS_IDS as u128)
            .map(tid)
            .collect::<Vec<_>>(),
    );
    let repeated = GetTenantsRequest::new(vec![tid(1)])
        .with_status([TenantStatus::Active, TenantStatus::Active]);
    for req in [too_many, repeated] {
        let local = tree.get_tenants(&req).unwrap_err();
        let remote = client.get_tenants(ctx(), req).await.unwrap_err();
        assert_eq!(format!("{remote:?}"), format!("{local:?}"));
    }

    let zero = GetDescendantsOptions::new().with_limit(0);
    let garbage =
        GetDescendantsOptions::new().with_cursor(DescendantsCursor::from_token("garbage"));
    for options in [zero, garbage] {
        let local = tree.get_descendants(tid(1), &options).unwrap_err();
        let remote = client
            .get_descendants(ctx(), tid(1), options)
            .await
            .unwrap_err();
        assert!(
            matches!(remote, CanonicalError::InvalidArgument { .. }),
            "{remote:?}"
        );
        assert_eq!(format!("{remote:?}"), format!("{local:?}"));
    }

    assert_eq!(mock.total_calls(), 0, "nothing out of bounds is sent");
}

#[tokio::test]
async fn backend_failures_keep_their_category_and_lose_their_text() {
    let mock = Arc::new(MockTenantResolver::with_tenants(tenants()));
    mock.fail(
        Operation::GetTenant,
        CanonicalError::service_unavailable()
            .with_detail(SECRET)
            .with_retry_after_seconds(3)
            .create(),
    );
    mock.fail(
        Operation::GetRootTenant,
        CanonicalError::internal(SECRET).create(),
    );
    let client = client_for(mock).await;

    let unavailable = client
        .get_tenant(ctx(), tid(1), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(
        matches!(unavailable, CanonicalError::ServiceUnavailable { .. }),
        "{unavailable:?}"
    );
    assert_eq!(unavailable.retry_after_seconds(), Some(3));

    let internal = client
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();
    assert!(
        matches!(internal, CanonicalError::Internal { .. }),
        "{internal:?}"
    );

    for err in [unavailable, internal] {
        assert!(!format!("{err:?} {err}").contains(SECRET), "{err:?}");
    }
}

#[tokio::test]
async fn only_an_id_that_can_be_missing_in_this_call_counts_as_absent() {
    let mock = Arc::new(MockTenantResolver::with_tenants(tenants()));
    let missing = tid(99);
    for op in [
        Operation::GetTenant,
        Operation::GetRootTenant,
        Operation::GetTenants,
        Operation::GetAncestors,
        Operation::GetDescendants,
        Operation::IsAncestor,
    ] {
        mock.fail(op, tenant_not_found(missing));
    }
    let client = client_for(mock).await;
    let errors = [
        client
            .get_tenant(ctx(), tid(1), GetTenantOptions::new())
            .await
            .unwrap_err(),
        client
            .get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await
            .unwrap_err(),
        // Even a requested id must be skipped when missing in a batch.
        client
            .get_tenants(ctx(), GetTenantsRequest::new(vec![missing]))
            .await
            .unwrap_err(),
        client
            .get_ancestors(ctx(), tid(1), GetAncestorsOptions::new())
            .await
            .unwrap_err(),
        client
            .get_descendants(ctx(), tid(1), GetDescendantsOptions::new())
            .await
            .unwrap_err(),
        client
            .is_ancestor(ctx(), IsAncestorRequest::new(tid(1), tid(2)))
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    }
    for (ancestor, descendant) in [(tid(1), missing), (missing, tid(2))] {
        let err = client
            .is_ancestor(ctx(), IsAncestorRequest::new(ancestor, descendant))
            .await
            .unwrap_err();
        assert_eq!(
            tenant_resolver_sdk::error::not_found_tenant_id(&err),
            Some(missing)
        );
    }
}

/// A resolver that answers every lookup with tenant 2, whatever was asked.
struct AnswersForTwo(TenantTree);

#[async_trait::async_trait]
impl PlatformTenantResolverApi for AnswersForTwo {
    async fn get_tenant(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetTenantOptions,
    ) -> Result<tenant_resolver_sdk::GetTenantResponse, CanonicalError> {
        self.0.get_tenant(tid(2))
    }
    async fn get_root_tenant(
        &self,
        _: PlatformSecurityContext,
        _: GetRootTenantOptions,
    ) -> Result<tenant_resolver_sdk::GetRootTenantResponse, CanonicalError> {
        self.0.get_root_tenant()
    }
    async fn get_tenants(
        &self,
        _: PlatformSecurityContext,
        _: GetTenantsRequest,
    ) -> Result<tenant_resolver_sdk::GetTenantsResponse, CanonicalError> {
        self.0.get_tenants(&GetTenantsRequest::new(vec![tid(2)]))
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<tenant_resolver_sdk::GetAncestorsResponse, CanonicalError> {
        self.0.get_ancestors(tid(2), &options)
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<tenant_resolver_sdk::GetDescendantsPage, CanonicalError> {
        self.0.get_descendants(tid(2), &options)
    }
    async fn is_ancestor(
        &self,
        _: PlatformSecurityContext,
        req: IsAncestorRequest,
    ) -> Result<tenant_resolver_sdk::IsAncestorResponse, CanonicalError> {
        self.0.is_ancestor(&req)
    }
}

/// The routes serve the double as it is, so only the client can refuse.
#[tokio::test]
async fn an_answer_about_another_tenant_is_internal() {
    let client = client_for(Arc::new(AnswersForTwo(TenantTree::new(tenants())))).await;
    let errors = [
        client
            .get_tenant(ctx(), tid(1), GetTenantOptions::new())
            .await
            .unwrap_err(),
        client
            .get_tenants(ctx(), GetTenantsRequest::new(vec![tid(1), tid(3)]))
            .await
            .unwrap_err(),
        client
            .get_ancestors(ctx(), tid(1), GetAncestorsOptions::new())
            .await
            .unwrap_err(),
        client
            .get_descendants(ctx(), tid(1), GetDescendantsOptions::new())
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    }

    // Asked for 2, answered for 2: accepted, alone or as a part of a batch.
    client
        .get_ancestors(ctx(), tid(2), GetAncestorsOptions::new())
        .await
        .unwrap();
    let batch = client
        .get_tenants(ctx(), GetTenantsRequest::new(vec![tid(1), tid(2)]))
        .await
        .unwrap();
    assert_eq!(batch.tenants.len(), 1);
    assert_eq!(batch.tenants[0].id, tid(2));
}

#[tokio::test]
async fn a_generic_not_found_is_unavailable_never_absence() {
    // No tenant-resolver routes at all: every call meets the router's own 404.
    let client =
        PlatformTenantResolverApiRestClient::new(ClientConfig::new(serve(Router::new()).await))
            .unwrap();

    let err = client
        .get_tenant(ctx(), tid(1), GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(!is_tenant_not_found(&err), "{err:?}");
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn missing_barrier_flags_in_lookup_and_ancestor_responses_are_internal() {
    let router = Router::new()
        .route(
            "/tenant-resolver/v1/platform/tenants/{id}",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "tenant": {"id": tid(1), "name": "root", "status": "active"}
                }))
            }),
        )
        .route(
            "/tenant-resolver/v1/platform/tenants/{id}/ancestors",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "tenant": {
                        "id": tid(2), "status": "active",
                        "parent_id": tid(1), "self_managed": false
                    },
                    "ancestors": [{"id": tid(1), "status": "active"}]
                }))
            }),
        );
    let client =
        PlatformTenantResolverApiRestClient::new(ClientConfig::new(serve(router).await)).unwrap();
    let err = client
        .get_tenant(ctx(), tid(1), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    let options = GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore);
    let err = client
        .get_ancestors(ctx(), tid(2), options)
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

#[tokio::test]
async fn an_undecodable_answer_is_internal() {
    let router = Router::new().route(
        "/tenant-resolver/v1/platform/tenants/{id}",
        axum::routing::get(|| async {
            (
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                format!(r#"{{"tenant":{{"id":"{}","status":"{SECRET}"}}}}"#, tid(1)),
            )
        }),
    );
    let client =
        PlatformTenantResolverApiRestClient::new(ClientConfig::new(serve(router).await)).unwrap();

    let err = client
        .get_tenant(ctx(), tid(1), GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    assert!(!format!("{err:?} {err}").contains(SECRET), "{err:?}");
}

/// The exported `OpenAPI` lists every route with its path and query parameters,
/// its success body, the standard errors, `503` and `504`. Both POST routes also have
/// `415` and `422`.
#[test]
fn the_openapi_covers_every_route_parameter_and_response() {
    let openapi = OpenApiRegistryImpl::new();
    let service: Arc<dyn PlatformTenantResolverApi> = Arc::new(MockTenantResolver::new());
    let _router: Router =
        register_platform_tenant_resolver_api_rest_routes(Router::new(), &openapi, service);
    let api = serde_json::to_value(
        openapi
            .build_openapi(&toolkit::api::OpenApiInfo::default())
            .unwrap(),
    )
    .unwrap();

    for model in ["TenantInfo", "TenantRef"] {
        let required = &api["components"]["schemas"][model]["required"];
        assert!(
            required
                .as_array()
                .is_some_and(|fields| fields.iter().any(|f| f == "self_managed")),
            "{model} must require self_managed, got {required}"
        );
    }
    let routes = [
        (
            "/tenant-resolver/v1/platform/tenants/{id}",
            "get",
            &["id"][..],
        ),
        ("/tenant-resolver/v1/platform/root-tenant", "get", &[][..]),
        (
            "/tenant-resolver/v1/platform/tenants:batchGet",
            "post",
            &[][..],
        ),
        (
            "/tenant-resolver/v1/platform/tenants/{id}/ancestors",
            "get",
            &["id", "barrier_mode"][..],
        ),
        (
            "/tenant-resolver/v1/platform/tenants/{id}/descendants",
            "get",
            &[
                "id",
                "status",
                "barrier_mode",
                "max_depth",
                "limit",
                "cursor",
            ][..],
        ),
        (
            "/tenant-resolver/v1/platform/tenants:checkAncestry",
            "post",
            &[][..],
        ),
    ];
    assert_eq!(api["paths"].as_object().unwrap().len(), routes.len());
    for (path, verb, params) in routes {
        let op = &api["paths"][path][verb];
        assert!(op.is_object(), "{verb} {path} missing: {}", api["paths"]);
        assert_eq!(
            op["security"],
            serde_json::json!([{ "internalToken": [] }]),
            "{verb} {path} requires a workload token"
        );
        let documented: Vec<&str> = op["parameters"]
            .as_array()
            .map(|ps| ps.iter().filter_map(|p| p["name"].as_str()).collect())
            .unwrap_or_default();
        for param in params {
            assert!(
                documented.contains(param),
                "{path}: {param} not in {documented:?}"
            );
        }
        for status in ["200", "400", "401", "403", "404", "500", "503", "504"] {
            assert!(
                op["responses"][status].is_object(),
                "{path}: no {status} in {}",
                op["responses"]
            );
        }
        assert_eq!(
            op["responses"]["504"]["content"]["application/problem+json"]["schema"]["$ref"],
            "#/components/schemas/Problem",
            "{path}: the host timeout must be a Problem"
        );
    }
    for (action, schema) in [
        ("batchGet", "GetTenantsRequest"),
        ("checkAncestry", "IsAncestorRequest"),
    ] {
        let path = format!("/tenant-resolver/v1/platform/tenants:{action}");
        let post = &api["paths"][&path]["post"];
        assert_eq!(
            post["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            format!("#/components/schemas/{schema}")
        );
        for status in ["415", "422"] {
            assert!(
                post["responses"][status].is_object(),
                "{path} must document {status}"
            );
        }
    }
    let required = api["components"]["schemas"]["IsAncestorRequest"]["required"]
        .as_array()
        .unwrap();
    assert_eq!(required.len(), 2);
    for field in ["ancestor_id", "descendant_id"] {
        assert!(
            required.iter().any(|name| name == field),
            "{field} must be required"
        );
    }
    let get = &api["paths"]["/tenant-resolver/v1/platform/tenants/{id}"]["get"];
    assert!(
        get["responses"]["415"].is_null(),
        "a GET has no body to refuse"
    );
}

/// The REST binding names every contract method and its inputs: `provides`
/// refuses a binding that does not validate.
#[test]
fn the_rest_binding_validates_against_the_contract() {
    toolkit_contract::ir::validation::validate_http_binding(
        &tenant_resolver_sdk::platform_tenant_resolver_api_ir(),
        &tenant_resolver_sdk::platform_tenant_resolver_api_rest_http_binding(),
    )
    .unwrap();
}

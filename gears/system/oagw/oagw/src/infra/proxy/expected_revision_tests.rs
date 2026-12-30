//! `ExpectedRevision` on `proxy_request`, through the in-process SDK client:
//! a caller that resolved a target sends the revision it got, and the call
//! runs only while the configuration is still that one.
//!
//! Tenant tree: Root → Child. The root shares its API key; the child has an
//! upstream of its own on the same alias and server, so the root's upstream
//! is merged into every answer the child gets.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use oagw_sdk::api::ServiceGatewayClientV1;
use oagw_sdk::{
    AuthConfig, Body, ConfigurationRevision, CreateRouteRequest, CreateUpstreamRequest, Endpoint,
    ExpectedRevision, HTTP_PROTOCOL_ID, HttpMatch, HttpMethod, MatchRules, PathSuffixMode,
    RateLimitAlgorithm, RateLimitConfig, RateLimitScope, RateLimitStrategy, Route, Scheme, Server,
    SharingMode, SustainedRate, UpdateRouteRequest, UpdateUpstreamRequest, Upstream, Window,
};
use tenant_resolver_sdk::TenantId;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::credstore_spy::{CredStoreSpy, SpySecret};
use crate::domain::gts_helpers::APIKEY_AUTH_PLUGIN_ID;
use crate::domain::test_support::{
    DenyingAuthZResolverClient, MockTenantResolverClient, TestCpBuilder, TestDpBuilder,
    build_test_gateway,
};

const ALIAS: &str = "svc";
const PATH: &str = "/v1/x";

fn ctx(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_tenant_id(tenant)
        .subject_id(Uuid::new_v4())
        .build()
        .unwrap()
}

/// A server on a free port, and how many requests reached it.
async fn server() -> (Server, Arc<AtomicUsize>) {
    async fn count(State(hits): State<Arc<AtomicUsize>>) -> &'static str {
        hits.fetch_add(1, Ordering::SeqCst);
        "ok"
    }
    let hits = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route(PATH, axum::routing::post(count))
        .with_state(hits.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = Server {
        endpoints: vec![Endpoint {
            scheme: Scheme::Http,
            host: "127.0.0.1".into(),
            port,
        }],
    };
    (server, hits)
}

fn per_hour(rate: u32, sharing: SharingMode) -> RateLimitConfig {
    RateLimitConfig {
        sharing,
        algorithm: RateLimitAlgorithm::TokenBucket,
        sustained: SustainedRate {
            rate,
            window: Window::Hour,
        },
        burst: None,
        budget: None,
        scope: RateLimitScope::Tenant,
        strategy: RateLimitStrategy::Reject,
        cost: 1,
        response_headers: false,
    }
}

fn root_key() -> AuthConfig {
    AuthConfig {
        plugin_type: APIKEY_AUTH_PLUGIN_ID.into(),
        sharing: SharingMode::Inherit,
        config: Some(HashMap::from([
            ("header".into(), "x-api-key".into()),
            ("secret_ref".into(), "cred://root-key".into()),
        ])),
    }
}

fn post_path() -> MatchRules {
    MatchRules {
        http: Some(HttpMatch {
            methods: vec![HttpMethod::Post],
            path: PATH.into(),
            query_allowlist: vec![],
            path_suffix_mode: PathSuffixMode::Disabled,
        }),
        grpc: None,
    }
}

struct Fx {
    gw: Arc<dyn ServiceGatewayClientV1>,
    store: Arc<CredStoreSpy>,
    server: Server,
    hits: Arc<AtomicUsize>,
    root: SecurityContext,
    child: SecurityContext,
    root_upstream: Upstream,
    child_upstream: Upstream,
    root_route: Route,
}

impl Fx {
    /// The child's upstream admits `child_rate` requests an hour; the root's
    /// route, which the child's shadows, enforces `root_route_rate`.
    async fn new(child_rate: u32, root_route_rate: u32) -> Self {
        Self::with_data_plane(TestDpBuilder::new(), child_rate, root_route_rate).await
    }

    async fn with_data_plane(dp: TestDpBuilder, child_rate: u32, root_route_rate: u32) -> Self {
        let (root, child) = (Uuid::new_v4(), Uuid::new_v4());
        let store = Arc::new(
            CredStoreSpy::with_entries(vec![
                SpySecret::new("cred://root-key", "root-secret").owned_by(root),
            ])
            .with_chains(HashMap::from([
                (root, vec![root]),
                (child, vec![child, root]),
            ])),
        );
        let gw = build_test_gateway(
            &ClientHub::new(),
            TestCpBuilder::new()
                .with_tenant_resolver(MockTenantResolverClient::with_hierarchy(vec![
                    TenantId(root),
                    TenantId(child),
                ]))
                .with_credstore(store.clone()),
            dp,
        );
        let (root, child) = (ctx(root), ctx(child));
        let (server, hits) = server().await;

        let root_upstream = gw
            .create_upstream(
                root.clone(),
                CreateUpstreamRequest::builder(server.clone(), HTTP_PROTOCOL_ID)
                    .alias(ALIAS)
                    .auth(root_key())
                    .build(),
            )
            .await
            .unwrap();
        let root_route = gw
            .create_route(
                root.clone(),
                CreateRouteRequest::builder(root_upstream.id, post_path())
                    .rate_limit(per_hour(root_route_rate, SharingMode::Enforce))
                    .build(),
            )
            .await
            .unwrap();
        let child_upstream = gw
            .create_upstream(
                child.clone(),
                CreateUpstreamRequest::builder(server.clone(), HTTP_PROTOCOL_ID)
                    .alias(ALIAS)
                    .rate_limit(per_hour(child_rate, SharingMode::Private))
                    .build(),
            )
            .await
            .unwrap();
        gw.create_route(
            child.clone(),
            CreateRouteRequest::builder(child_upstream.id, post_path()).build(),
        )
        .await
        .unwrap();
        Self {
            gw,
            store,
            server,
            hits,
            root,
            child,
            root_upstream,
            child_upstream,
            root_route,
        }
    }

    async fn resolve(&self) -> ConfigurationRevision {
        let resolved = self
            .gw
            .resolve_proxy_target(self.child.clone(), ALIAS, "POST", PATH)
            .await
            .unwrap();
        assert_eq!(resolved.upstream.id, self.child_upstream.id);
        assert_eq!(resolved.auth_owner_tenant_id, self.root_upstream.tenant_id);
        resolved.revision
    }

    async fn tag_root(&self, tag: &str) {
        self.gw
            .update_upstream(
                self.root.clone(),
                self.root_upstream.id,
                UpdateUpstreamRequest::builder(self.server.clone(), HTTP_PROTOCOL_ID)
                    .alias(ALIAS)
                    .auth(root_key())
                    .tags(vec![tag.into()])
                    .build(),
            )
            .await
            .unwrap();
    }

    /// Proxy as the child; the status on success.
    async fn call(
        &self,
        path: &str,
        expected: Option<&ConfigurationRevision>,
    ) -> Result<u16, CanonicalError> {
        let mut req = http::Request::post(format!("/{ALIAS}{path}"))
            .body(Body::Empty)
            .unwrap();
        if let Some(expected) = expected {
            req.extensions_mut()
                .insert(ExpectedRevision(expected.clone()));
        }
        let resp = self.gw.proxy_request(self.child.clone(), req).await?;
        Ok(resp.status().as_u16())
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    /// How often the credential store was read.
    fn secret_reads(&self) -> usize {
        self.store.gets().len()
    }
}

/// The mismatch answer: 400 `failed_precondition` with one `VERSION`
/// violation on the alias.
#[track_caller]
fn assert_mismatch(result: Result<u16, CanonicalError>) {
    let problem = Problem::from(result.unwrap_err());
    assert_eq!(problem.status, Some(400), "{problem:?}");
    let violations = problem.context["violations"].as_array().unwrap();
    assert_eq!(violations.len(), 1, "{problem:?}");
    assert_eq!(violations[0]["type"], oagw_sdk::precondition::VERSION);
    assert_eq!(violations[0]["subject"], ALIAS);
}

#[track_caller]
fn assert_status(result: Result<u16, CanonicalError>, status: u16) {
    let problem = Problem::from(result.unwrap_err());
    assert_eq!(problem.status, Some(status), "{problem:?}");
}

/// A stale revision stops the call before it has any effect: no credential
/// is read, no limit is charged and nothing is sent. The current revision
/// passes, and then the one admitted request of the hour is still there.
#[tokio::test]
async fn a_stale_revision_stops_the_call_without_side_effects() {
    let fx = Fx::new(1, 100).await;
    let stale = fx.resolve().await;
    fx.tag_root("changed").await;
    let current = fx.resolve().await;
    assert_ne!(stale, current, "the ancestor merged into the answer counts");
    fx.store.clear_gets();

    for _ in 0..3 {
        assert_mismatch(fx.call(PATH, Some(&stale)).await);
    }
    // One OAGW did not issue is only another value.
    assert_mismatch(
        fx.call(PATH, Some(&ConfigurationRevision::from_opaque("unknown")))
            .await,
    );
    assert_eq!((fx.secret_reads(), fx.hits()), (0, 0));

    // A caller may keep the text of a revision and present it later.
    let kept = ConfigurationRevision::from_opaque(current.as_str());
    assert_eq!(fx.call(PATH, Some(&kept)).await.unwrap(), 200);
    assert_eq!((fx.secret_reads(), fx.hits()), (1, 1));

    // The limit does hold, and the revision is compared before it.
    assert_status(fx.call(PATH, Some(&current)).await, 429);
    assert_mismatch(fx.call(PATH, Some(&stale)).await);
    assert_eq!(fx.hits(), 1);
}

/// Without the extension a request runs on the configuration of the moment.
#[tokio::test]
async fn without_an_expected_revision_changes_do_not_matter() {
    let fx = Fx::new(100, 100).await;
    assert_eq!(fx.call(PATH, None).await.unwrap(), 200);
    fx.tag_root("changed").await;
    assert_eq!(fx.call(PATH, None).await.unwrap(), 200);
    assert_eq!(fx.hits(), 2);
}

/// A shadowed parent route that enforces only a rate limit is not part of
/// the revision: after the parent lowers the limit the revision the child
/// holds stays valid, and the proxy applies the new limit to its calls.
#[tokio::test]
async fn a_new_limit_of_a_shadowed_route_keeps_the_revision_and_applies() {
    let fx = Fx::new(100, 100).await;
    let held = fx.resolve().await;
    assert_eq!(fx.call(PATH, Some(&held)).await.unwrap(), 200);

    let updated = fx
        .gw
        .update_route(
            fx.root.clone(),
            fx.root_route.id,
            UpdateRouteRequest::builder(post_path())
                .rate_limit(per_hour(1, SharingMode::Enforce))
                .build(),
        )
        .await
        .unwrap();
    assert!(updated.revision > fx.root_route.revision);
    assert_eq!(fx.resolve().await, held);

    let mut admitted = 0;
    let refused = loop {
        match fx.call(PATH, Some(&held)).await {
            Ok(status) => {
                assert_eq!(status, 200);
                admitted += 1;
                assert!(admitted <= 1, "the new limit is one an hour");
            }
            Err(e) => break e,
        }
    };
    assert_status(Err(refused), 429);
}

/// The caller's authorization and the resolution come first: a stale
/// revision reveals nothing to a denied caller, and a path without a route
/// is not found.
#[tokio::test]
async fn authorization_and_resolution_come_before_the_revision() {
    let stale = ConfigurationRevision::from_opaque("stale");
    let fx = Fx::new(100, 100).await;
    assert_status(fx.call("/no/such/route", Some(&stale)).await, 404);

    let denied = Fx::with_data_plane(
        TestDpBuilder::new().with_authz_client(Arc::new(DenyingAuthZResolverClient)),
        100,
        100,
    )
    .await;
    assert_status(denied.call(PATH, Some(&stale)).await, 403);
    assert_eq!((fx.hits(), denied.hits()), (0, 0));
}

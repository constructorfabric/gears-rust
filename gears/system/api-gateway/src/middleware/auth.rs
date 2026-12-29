//! The gateway's route auth policy and its tenant-plane layer.
//!
//! The planes themselves are the shared ones (`toolkit-http-middleware`): one
//! plane per request ([`retain_route_plane`]), platform admission
//! ([`admit_platform_request`]) and tenant bearer validation with its RFC 6750
//! challenges ([`authenticate_tenant_bearer`]). What stays here is the policy
//! that couples to the gateway: per-method `matchit` patterns, the reverse-proxy
//! route table (`toolkit-gateway`, which itself depends on the shared crate),
//! `require_auth_by_default`, and the CORS preflight pass the gateway's CORS
//! layer relies on.

use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue, Method};
use axum::response::IntoResponse;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
};

use crate::middleware::common;

use authn_resolver_sdk::bearer::{BearerFailure, authenticate_bearer};
use authn_resolver_sdk::{AuthNResolverApi, RejectionReason};
use secrecy::SecretString;
use toolkit_gateway::ProxyRegistry;
use toolkit_http_middleware::{
    MixedCredentials, admit_platform_request, adopt_credential_header, authenticate_tenant_bearer,
    retain_route_plane,
};
use toolkit_security::constants::INTERNAL_TOKEN_HEADER;
use toolkit_security::{
    AuthNError, BearerAuthenticator, CredentialHeader, RouteAuth, SecurityContext,
};

/// Route matcher for a specific HTTP method (authenticated routes).
#[derive(Clone)]
pub struct RouteMatcher {
    matcher: matchit::Router<()>,
}

impl RouteMatcher {
    fn new() -> Self {
        Self {
            matcher: matchit::Router::new(),
        }
    }

    fn insert(&mut self, path: &str) -> Result<(), matchit::InsertError> {
        self.matcher.insert(path, ())
    }

    fn find(&self, path: &str) -> bool {
        self.matcher.at(path).is_ok()
    }
}

/// Route matcher for anonymous (unauthenticated) routes.
///
/// "Anonymous" is the auth axis, distinct from external *visibility*: a route
/// in here requires no bearer token. Do not conflate with `exposed`
/// (visibility) elsewhere in the codebase.
#[derive(Clone)]
pub struct AnonymousRouteMatcher {
    matcher: matchit::Router<()>,
}

impl AnonymousRouteMatcher {
    fn new() -> Self {
        Self {
            matcher: matchit::Router::new(),
        }
    }

    fn insert(&mut self, path: &str) -> Result<(), matchit::InsertError> {
        self.matcher.insert(path, ())
    }

    fn find(&self, path: &str) -> bool {
        self.matcher.at(path).is_ok()
    }
}

/// Whether a route requires authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRequirement {
    /// No authentication required (public route).
    None,
    /// Authentication required.
    Required,
    /// Requires a validated `X-ToolKit-Internal-Token`; a presented bearer is never validated.
    Platform,
}

/// Request-scoped auth decision shared by the inner layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedRequirement(
    /// The route's resolved authentication requirement for this request.
    pub(crate) AuthRequirement,
);

/// Extra credential header by exact template. A declared HEAD is kept even when it accepts
/// none, so that it does not inherit GET's.
type CredentialHeaders = HashMap<Method, HashMap<String, Option<CredentialHeader>>>;

/// Gateway-specific route policy implementation
#[derive(Clone)]
pub struct GatewayRoutePolicy {
    route_matchers: Arc<HashMap<Method, RouteMatcher>>,
    anonymous_matchers: Arc<HashMap<Method, AnonymousRouteMatcher>>,
    /// Exact platform route templates: `/items/{id}` must not capture a declared `/items/special`.
    platform_routes: Arc<HashMap<Method, HashSet<String>>>,
    credential_headers: Arc<CredentialHeaders>,
    require_auth_by_default: bool,
    /// Reverse-proxy route table (embedded edge). When set, dynamically-
    /// registered proxy routes are resolved against it so each is enforced
    /// exactly as the owning gear declared. `None` when the proxy is disabled.
    proxy_registry: Option<Arc<ProxyRegistry>>,
}

impl GatewayRoutePolicy {
    #[must_use]
    pub fn new(
        route_matchers: Arc<HashMap<Method, RouteMatcher>>,
        anonymous_matchers: Arc<HashMap<Method, AnonymousRouteMatcher>>,
        require_auth_by_default: bool,
        proxy_registry: Option<Arc<ProxyRegistry>>,
    ) -> Self {
        Self {
            route_matchers,
            anonymous_matchers,
            platform_routes: Arc::new(HashMap::new()),
            credential_headers: Arc::new(HashMap::new()),
            require_auth_by_default,
            proxy_registry,
        }
    }

    /// The request’s cached auth requirement, or a fresh resolution.
    #[must_use]
    pub fn requirement_of(&self, req: &axum::extract::Request) -> AuthRequirement {
        req.extensions().get::<ResolvedRequirement>().map_or_else(
            || {
                let path = common::policy_path(req);
                if let Some(selection) = req.extensions().get::<toolkit_gateway::ProxySelection>() {
                    self.resolve_with_selection(req.method(), &path, Some(selection))
                } else {
                    self.resolve(req.method(), &path)
                }
            },
            |r| r.0,
        )
    }

    /// Platform templates take precedence over other auth declarations.
    #[must_use]
    pub fn with_platform_routes(
        mut self,
        platform_routes: Arc<HashMap<Method, HashSet<String>>>,
    ) -> Self {
        self.platform_routes = platform_routes;
        self
    }

    /// The credential header each declared route accepts besides the bearer, if any.
    #[must_use]
    pub fn with_credential_headers(
        mut self,
        routes: impl IntoIterator<Item = (Method, String, Option<CredentialHeader>)>,
    ) -> Self {
        let mut declared = CredentialHeaders::new();
        for (method, path, header) in routes {
            if header.is_some() || method == Method::HEAD {
                declared.entry(method).or_default().insert(path, header);
            }
        }
        self.credential_headers = Arc::new(declared);
        self
    }

    /// The credential header `req`'s route accepts besides the bearer; undeclared HEAD
    /// inherits GET.
    ///
    /// A route this gateway serves answers from its own declaration, looked up by its exact
    /// template: a proxy selection is pinned on every request, so a gear's document that
    /// claims the same path must not widen a local route.
    fn credential_header_of(&self, req: &axum::extract::Request) -> Option<CredentialHeader> {
        if req
            .extensions()
            .get::<axum::extract::MatchedPath>()
            .is_none()
        {
            return req
                .extensions()
                .get::<toolkit_gateway::ProxySelection>()
                .and_then(toolkit_gateway::ProxySelection::credential_header);
        }
        if self.credential_headers.is_empty() {
            return None;
        }
        let path = common::policy_path(req);
        let declared = |method: &Method| self.credential_headers.get(method)?.get(&path).copied();
        declared(req.method())
            .or_else(|| {
                (*req.method() == Method::HEAD)
                    .then(|| declared(&Method::GET))
                    .flatten()
            })
            .flatten()
    }

    /// Resolve method/path auth; undeclared HEAD inherits GET.
    #[must_use]
    pub fn resolve(&self, method: &Method, path: &str) -> AuthRequirement {
        self.resolve_with_selection(method, path, None)
    }

    fn resolve_with_selection(
        &self,
        method: &Method,
        path: &str,
        selection: Option<&toolkit_gateway::ProxySelection>,
    ) -> AuthRequirement {
        self.resolve_declared(method, path, selection)
            .or_else(|| {
                (*method == Method::HEAD)
                    .then(|| self.resolve_declared(&Method::GET, path, selection))
                    .flatten()
            })
            .unwrap_or(if self.require_auth_by_default {
                AuthRequirement::Required
            } else {
                AuthRequirement::None
            })
    }

    /// The requirement declared for exactly `method` on `path`, if any.
    fn resolve_declared(
        &self,
        method: &Method,
        path: &str,
        selection: Option<&toolkit_gateway::ProxySelection>,
    ) -> Option<AuthRequirement> {
        // Platform-only first: no other declaration may relax it.
        if self
            .platform_routes
            .get(method)
            .is_some_and(|paths| paths.contains(path))
        {
            return Some(AuthRequirement::Platform);
        }

        // Check if route is explicitly authenticated
        let is_authenticated = self
            .route_matchers
            .get(method)
            .is_some_and(|matcher| matcher.find(path));

        // Check if the route is explicitly anonymous (no auth) using pattern
        // matching. This is the auth axis, not external visibility.
        let is_anonymous = self
            .anonymous_matchers
            .get(method)
            .is_some_and(|matcher| matcher.find(path));

        // Anonymous routes should not be forced to auth by default
        if is_anonymous {
            return Some(AuthRequirement::None);
        }

        // Dynamically-registered proxy routes are not in the static matchers.
        // Consult the reverse-proxy registry so each proxied route is enforced
        // exactly as the owning gear declared (authenticated vs anonymous).
        let proxy_auth = selection.map_or_else(
            || {
                self.proxy_registry
                    .as_ref()
                    .and_then(|registry| registry.requires_auth(method, path))
            },
            toolkit_gateway::ProxySelection::requires_auth,
        );
        if let Some(authenticated) = proxy_auth {
            return Some(if authenticated {
                AuthRequirement::Required
            } else {
                AuthRequirement::None
            });
        }

        // Statically-registered routes are the fallback when no proxy entry exists.
        is_authenticated.then_some(AuthRequirement::Required)
    }
}

/// Shared state for the authentication middleware.
#[derive(Clone)]
pub struct AuthState {
    pub authn_client: Arc<dyn AuthNResolverApi>,
    pub route_policy: GatewayRoutePolicy,
}

/// The gateway's tenant bearer authenticator for one request, borrowing
/// [`AuthState::authn_client`]: the `AuthN` SDK's [`authenticate_bearer`]
/// (the core of the SDK's bearer adapter), plus the gateway's log line for each
/// resolver outcome.
///
/// [`AuthNError`] carries no resolver detail, so the rejection reason, failure
/// category and operator reason are logged here, before the mapping drops
/// them. Only fixed labels are logged, never the token or resolver
/// diagnostics. The shared [`authenticate_tenant_bearer`] does not log these
/// outcomes again.
struct ResolverBearerAuthenticator<'a>(&'a dyn AuthNResolverApi);

impl BearerAuthenticator for ResolverBearerAuthenticator<'_> {
    fn authenticate(
        &self,
        token: &str,
    ) -> impl Future<Output = Result<SecurityContext, AuthNError>> + Send {
        let presented = SecretString::from(token.to_owned());
        async move {
            authenticate_bearer(self.0, &presented)
                .await
                .map_err(|failure| {
                    log_bearer_failure(failure);
                    AuthNError::from(failure)
                })
        }
    }
}

/// A rejection is a client error and stays at debug; resolver failures are
/// errors.
fn log_bearer_failure(failure: BearerFailure) {
    match failure {
        BearerFailure::Rejected(reason) => log_rejected(reason),
        BearerFailure::Unavailable(category) => log_unavailable(category),
        BearerFailure::CallFailed { category, reason } => log_call_failed(category, reason),
        BearerFailure::UnusableIdentity => {
            log_invalid_result("AuthN returned an unusable identity");
        }
        _ => log_invalid_result("AuthN returned an unknown outcome"),
    }
}

fn log_rejected(reason: RejectionReason) {
    tracing::debug!(reason = reason.as_str(), "AuthN rejected the bearer");
}

fn log_unavailable(category: &'static str) {
    tracing::error!(category, "AuthN unavailable");
}

fn log_call_failed(category: &'static str, reason: &'static str) {
    tracing::error!(category, reason, "AuthN call failed");
}

fn log_invalid_result(message: &'static str) {
    tracing::error!("{message}");
}

/// Helper to build `GatewayRoutePolicy` from per-route auth declarations.
///
/// Duplicate `(method, path)` entries are deduplicated per auth kind; a platform
/// declaration wins over any other declaration of the same route.
///
/// # Errors
///
/// Returns an error if a route pattern cannot be inserted into the matcher.
pub fn build_route_policy(
    cfg: &crate::config::ApiGatewayConfig,
    routes: impl IntoIterator<Item = (Method, String, RouteAuth)>,
    proxy_registry: Option<Arc<ProxyRegistry>>,
) -> Result<GatewayRoutePolicy, anyhow::Error> {
    let mut authenticated_routes: HashMap<Method, HashSet<String>> = HashMap::new();
    let mut anonymous_routes: HashMap<Method, HashSet<String>> = HashMap::new();
    let mut platform_routes_map: HashMap<Method, HashSet<String>> = HashMap::new();
    for (method, path, auth) in routes {
        let by_kind = match auth {
            RouteAuth::Authenticated => &mut authenticated_routes,
            RouteAuth::Anonymous => &mut anonymous_routes,
            RouteAuth::Platform => &mut platform_routes_map,
        };
        by_kind.entry(method).or_default().insert(path);
    }

    // Build route matchers per HTTP method (authenticated routes)
    let mut route_matchers_map: HashMap<Method, RouteMatcher> = HashMap::new();

    for (method, paths) in authenticated_routes {
        let matcher = route_matchers_map
            .entry(method)
            .or_insert_with(RouteMatcher::new);
        for path in paths {
            matcher
                .insert(&path)
                .map_err(|e| anyhow::anyhow!("Failed to insert route pattern '{path}': {e}"))?;
        }
    }

    // Build anonymous matchers per HTTP method
    let mut anonymous_matchers_map: HashMap<Method, AnonymousRouteMatcher> = HashMap::new();

    for (method, paths) in anonymous_routes {
        let matcher = anonymous_matchers_map
            .entry(method)
            .or_insert_with(AnonymousRouteMatcher::new);
        for path in paths {
            matcher.insert(&path).map_err(|e| {
                anyhow::anyhow!("Failed to insert anonymous route pattern '{path}': {e}")
            })?;
        }
    }

    Ok(GatewayRoutePolicy::new(
        Arc::new(route_matchers_map),
        Arc::new(anonymous_matchers_map),
        cfg.require_auth_by_default,
        proxy_registry,
    )
    .with_platform_routes(Arc::new(platform_routes_map)))
}

/// Keep one plane per request before either authenticator runs, even with `auth_disabled`:
/// [`retain_route_plane`] refuses both credentials and drops the one the route's plane
/// does not use.
///
/// Before that, a route that declares a [`CredentialHeader`] has its value turned into the
/// bearer ([`adopt_credential_header`]), so it counts as the tenant credential here and is an
/// ordinary bearer for everything after. Only a route that requires a tenant bearer does this.
/// The answer is then kept out of shared caches ([`keep_from_shared_caches`]).
pub async fn route_plane_middleware(
    axum::extract::State(route_policy): axum::extract::State<GatewayRoutePolicy>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let requirement = route_policy.requirement_of(&req);
    let auth = match requirement {
        AuthRequirement::None => RouteAuth::Anonymous,
        AuthRequirement::Required => RouteAuth::Authenticated,
        AuthRequirement::Platform => RouteAuth::Platform,
    };
    let adopted = if requirement == AuthRequirement::Required
        && let Some(header) = route_policy.credential_header_of(&req)
        && req.headers().contains_key(header.header_name())
    {
        // As in `retain_route_plane`, the answer to both planes does not depend on the
        // form of either credential.
        if req.headers().contains_key(INTERNAL_TOKEN_HEADER) {
            tracing::info!(
                method = %req.method(),
                path = %common::policy_path(&req),
                reason = MixedCredentials::REASON,
                "request refused: credentials of both auth planes"
            );
            return MixedCredentials.into_response();
        }
        if let Err(refusal) = adopt_credential_header(header, &mut req) {
            return refusal.into_response();
        }
        true
    } else {
        false
    };
    if let Err(refusal) = retain_route_plane(auth, &mut req) {
        return refusal.into_response();
    }
    req.extensions_mut()
        .insert(ResolvedRequirement(requirement));
    let mut response = next.run(req).await;
    if adopted {
        keep_from_shared_caches(response.headers_mut());
    }
    response
}

/// Give the answer to a credential header the protection HTTP gives to `Authorization`.
///
/// A shared cache does not store the answer to a request with `Authorization` unless it says
/// `public`, `s-maxage` or `must-revalidate` (RFC 9111 section 3.5). A cache in front of the
/// gateway does not know that `x-api-key` is a credential, so unless the answer says one of
/// those, `private` is added to it.
fn keep_from_shared_caches(headers: &mut HeaderMap) {
    let mut value = Vec::new();
    for line in headers.get_all(CACHE_CONTROL) {
        if !value.is_empty() {
            value.extend_from_slice(b", ");
        }
        value.extend_from_slice(line.as_bytes());
    }
    // An unreadable value names no directive, so it is replaced.
    let current = std::str::from_utf8(&value).unwrap_or_default();
    // Outside quotes only: `private="public"` names a header field, not a directive. The quotes
    // stay, and a backslash inside them escapes the next character.
    let (mut quoted, mut escaped) = (false, false);
    let mut unquoted = String::with_capacity(current.len());
    for c in current.chars() {
        if escaped {
            escaped = false;
        } else if c == '"' {
            quoted = !quoted;
            unquoted.push(c);
        } else if quoted {
            escaped = c == '\\';
        } else {
            unquoted.push(c);
        }
    }
    let settled = unquoted.split(',').any(|directive| {
        let directive = directive.trim();
        let name = directive.split('=').next().unwrap_or_default().trim();
        ["public", "s-maxage", "must-revalidate", "no-store"]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
            // `private="field"` still lets a shared cache store the rest.
            || directive.eq_ignore_ascii_case("private")
    });
    if settled {
        return;
    }
    // After a quote that never closes, an appended `private` would be part of the quoted text.
    let kept = if quoted || current.trim().is_empty() {
        None
    } else {
        HeaderValue::from_str(&format!("{current}, private")).ok()
    };
    headers.insert(
        CACHE_CONTROL,
        kept.unwrap_or(HeaderValue::from_static("private")),
    );
}

/// Enforce platform admission even with `auth_disabled`; [`admit_platform_request`] marks an
/// admitted request with `PlatformAdmitted`, which lets scope enforcement skip it.
pub async fn platform_gate_middleware(
    axum::extract::State(route_policy): axum::extract::State<GatewayRoutePolicy>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Skip resolution entirely when no platform route is declared.
    let platform = !route_policy.platform_routes.is_empty()
        && route_policy.requirement_of(&req) == AuthRequirement::Platform;
    if !platform {
        return next.run(req).await;
    }
    if let Err(refusal) = admit_platform_request(&mut req) {
        return refusal.into_response();
    }
    next.run(req).await
}

/// Authentication middleware that validates tenant bearer tokens.
///
/// For each request:
/// 1. Skips CORS preflight requests
/// 2. Resolves the route's auth requirement via `GatewayRoutePolicy`
/// 3. For public routes: inserts anonymous `SecurityContext`
/// 4. For required routes: [`authenticate_tenant_bearer`] (the `OoP` listeners' check)
///    parses the bearer, validates it through the `AuthN` adapter and inserts
///    `SecurityContext`; a refusal carries its RFC 6750 challenge
pub async fn authn_middleware(
    axum::extract::State(state): axum::extract::State<AuthState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Skip CORS preflight — insert anonymous SecurityContext so downstream
    // handlers that extract Extension<SecurityContext> don't panic.
    if is_preflight_request(req.method(), req.headers()) {
        req.extensions_mut().insert(SecurityContext::anonymous());
        return next.run(req).await;
    }

    let requirement = state.route_policy.requirement_of(&req);
    req.extensions_mut()
        .insert(ResolvedRequirement(requirement));

    match requirement {
        AuthRequirement::None => {
            // `policy_path` allocates; `tracing` evaluates it only when debug is on.
            tracing::debug!(
                method = %req.method(),
                path = %common::policy_path(&req),
                "authentication skipped: public route"
            );
            req.extensions_mut().insert(SecurityContext::anonymous());
            next.run(req).await
        }
        // `instance` / `trace_id` of a refusal are filled by the canonical error
        // middleware (`toolkit::api::canonical_error_middleware`) on the way out —
        // this middleware sits inside its layer.
        AuthRequirement::Required => {
            let authenticator = ResolverBearerAuthenticator(state.authn_client.as_ref());
            match authenticate_tenant_bearer(&authenticator, &mut req).await {
                Ok(()) => next.run(req).await,
                Err(refusal) => refusal.into_response(),
            }
        }
        // Only the internal token admits a platform caller; the bearer is never validated
        // here, and `route_plane_middleware` has already dropped it.
        AuthRequirement::Platform => next.run(req).await,
    }
}

/// Check if this is a CORS preflight request
///
/// Preflight requests are OPTIONS requests with:
/// - Origin header present
/// - Access-Control-Request-Method header present
fn is_preflight_request(method: &Method, headers: &axum::http::HeaderMap) -> bool {
    method == Method::OPTIONS
        && headers.contains_key(axum::http::header::ORIGIN)
        && headers.contains_key(axum::http::header::ACCESS_CONTROL_REQUEST_METHOD)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use axum::http::Method;

    /// Helper to build `GatewayRoutePolicy` with given matchers
    fn build_test_policy(
        route_matchers: HashMap<Method, RouteMatcher>,
        anonymous_matchers: HashMap<Method, AnonymousRouteMatcher>,
        require_auth_by_default: bool,
    ) -> GatewayRoutePolicy {
        GatewayRoutePolicy::new(
            Arc::new(route_matchers),
            Arc::new(anonymous_matchers),
            require_auth_by_default,
            None,
        )
    }

    #[test]
    fn resolve_consults_proxy_registry_for_dynamic_routes() {
        use toolkit_gateway::{Endpoint, GearName, RouteTemplate};

        let registry = Arc::new(ProxyRegistry::new());
        registry.register(
            GearName::from("calc"),
            "calc-1",
            Endpoint::parse("http://calc:8080").unwrap(),
            vec![
                RouteTemplate::new(Method::GET, "/calc/v1/pub", false),
                RouteTemplate::new(Method::POST, "/calc/v1/secure", true),
            ],
        );

        // `require_auth_by_default = true`, but the proxy registry overrides per route.
        let policy = GatewayRoutePolicy::new(
            Arc::new(HashMap::new()),
            Arc::new(HashMap::new()),
            true,
            Some(registry),
        );

        assert_eq!(
            policy.resolve(&Method::GET, "/calc/v1/pub"),
            AuthRequirement::None
        );
        assert_eq!(
            policy.resolve(&Method::POST, "/calc/v1/secure"),
            AuthRequirement::Required
        );
        // A path not in the proxy registry falls back to `require_auth_by_default`.
        assert_eq!(
            policy.resolve(&Method::GET, "/unknown"),
            AuthRequirement::Required
        );
    }

    #[test]
    fn test_matchit_router_with_params() {
        let mut router = matchit::Router::new();
        router.insert("/users/{id}", "user_route").unwrap();

        let result = router.at("/users/42");
        assert!(
            result.is_ok(),
            "matchit should match /users/{{id}} against /users/42"
        );
        assert_eq!(*result.unwrap().value, "user_route");
    }

    #[test]
    fn build_route_policy_allows_colon_in_literal_paths() {
        let cfg = crate::config::ApiGatewayConfig::default();
        let routes = [
            (
                Method::GET,
                "events:poll".to_owned(),
                RouteAuth::Authenticated,
            ),
            (
                Method::GET,
                "events:stream".to_owned(),
                RouteAuth::Authenticated,
            ),
        ];

        if let Err(err) = build_route_policy(&cfg, routes, None) {
            panic!("literal colon route paths must not be interpreted as path parameters: {err}");
        }
    }

    #[test]
    fn explicit_public_route_with_path_params_returns_none() {
        let mut anonymous_matchers = HashMap::new();
        let mut matcher = AnonymousRouteMatcher::new();
        matcher.insert("/users/{id}").unwrap();

        anonymous_matchers.insert(Method::GET, matcher);

        let policy = build_test_policy(HashMap::new(), anonymous_matchers, true);

        // Path parameters should match concrete values
        let result = policy.resolve(&Method::GET, "/users/42");
        assert_eq!(result, AuthRequirement::None);
    }

    #[test]
    fn explicit_public_route_exact_match_returns_none() {
        let mut anonymous_matchers = HashMap::new();
        let mut matcher = AnonymousRouteMatcher::new();
        matcher.insert("/health").unwrap();
        anonymous_matchers.insert(Method::GET, matcher);

        let policy = build_test_policy(HashMap::new(), anonymous_matchers, true);

        let result = policy.resolve(&Method::GET, "/health");
        assert_eq!(result, AuthRequirement::None);
    }

    #[test]
    fn explicit_authenticated_route_returns_required() {
        let mut route_matchers = HashMap::new();
        let mut matcher = RouteMatcher::new();
        matcher.insert("/admin/metrics").unwrap();
        route_matchers.insert(Method::GET, matcher);

        let policy = build_test_policy(route_matchers, HashMap::new(), false);

        let result = policy.resolve(&Method::GET, "/admin/metrics");
        assert_eq!(result, AuthRequirement::Required);
    }

    #[test]
    fn route_without_requirement_with_require_auth_by_default_returns_required() {
        let policy = build_test_policy(HashMap::new(), HashMap::new(), true);

        let result = policy.resolve(&Method::GET, "/profile");
        assert_eq!(result, AuthRequirement::Required);
    }

    #[test]
    fn route_without_requirement_without_require_auth_by_default_returns_none() {
        let policy = build_test_policy(HashMap::new(), HashMap::new(), false);

        let result = policy.resolve(&Method::GET, "/profile");
        assert_eq!(result, AuthRequirement::None);
    }

    #[test]
    fn unknown_route_with_require_auth_by_default_true_returns_required() {
        let policy = build_test_policy(HashMap::new(), HashMap::new(), true);

        let result = policy.resolve(&Method::POST, "/unknown");
        assert_eq!(result, AuthRequirement::Required);
    }

    #[test]
    fn unknown_route_with_require_auth_by_default_false_returns_none() {
        let policy = build_test_policy(HashMap::new(), HashMap::new(), false);

        let result = policy.resolve(&Method::POST, "/unknown");
        assert_eq!(result, AuthRequirement::None);
    }

    #[test]
    fn public_route_overrides_require_auth_by_default() {
        let mut anonymous_matchers = HashMap::new();
        let mut matcher = AnonymousRouteMatcher::new();
        matcher.insert("/public").unwrap();
        anonymous_matchers.insert(Method::GET, matcher);

        let policy = build_test_policy(HashMap::new(), anonymous_matchers, true);

        let result = policy.resolve(&Method::GET, "/public");
        assert_eq!(result, AuthRequirement::None);
    }

    #[test]
    fn authenticated_route_has_priority_over_default() {
        let mut route_matchers = HashMap::new();
        let mut matcher = RouteMatcher::new();
        matcher.insert("/users/{id}").unwrap();
        route_matchers.insert(Method::GET, matcher);

        let policy = build_test_policy(route_matchers, HashMap::new(), false);

        let result = policy.resolve(&Method::GET, "/users/123");
        assert_eq!(result, AuthRequirement::Required);
    }

    #[test]
    fn explicit_anonymous_overrides_wildcard_authenticated_fallback() {
        // When a gateway registers a wildcard authenticated 404 the fallback
        // like `/{*rest}` (used to convert anonymous 404s to 401s),
        // grabs the anonymous routes too, causing 401 on them
        let mut anonymous_matchers = HashMap::new();
        let mut anonymous_matcher = AnonymousRouteMatcher::new();
        anonymous_matcher.insert("/v1/auth/config").unwrap();
        anonymous_matchers.insert(Method::GET, anonymous_matcher);

        let mut route_matchers = HashMap::new();
        let mut auth_matcher = RouteMatcher::new();
        auth_matcher.insert("/{*rest}").unwrap();
        route_matchers.insert(Method::GET, auth_matcher);

        let policy = build_test_policy(route_matchers, anonymous_matchers, true);

        assert_eq!(
            policy.resolve(&Method::GET, "/v1/auth/config"),
            AuthRequirement::None,
            "explicit public must win over wildcard authenticated fallback"
        );
        // Sanity: a path that only matches the wildcard fallback still requires auth.
        assert_eq!(
            policy.resolve(&Method::GET, "/some/other/path"),
            AuthRequirement::Required,
            "wildcard authenticated still applies to non-public paths"
        );
    }

    fn platform_policy(
        routes: &[(Method, &str)],
        route_matchers: HashMap<Method, RouteMatcher>,
        anonymous_matchers: HashMap<Method, AnonymousRouteMatcher>,
    ) -> GatewayRoutePolicy {
        let mut platform: HashMap<Method, HashSet<String>> = HashMap::new();
        for (method, path) in routes {
            platform
                .entry(method.clone())
                .or_default()
                .insert((*path).to_owned());
        }
        build_test_policy(route_matchers, anonymous_matchers, false)
            .with_platform_routes(Arc::new(platform))
    }

    #[test]
    fn platform_route_wins_over_every_other_declaration() {
        let mut anonymous_matchers = HashMap::new();
        let mut anonymous = AnonymousRouteMatcher::new();
        anonymous.insert("/p").unwrap();
        anonymous_matchers.insert(Method::POST, anonymous);

        let policy = platform_policy(&[(Method::POST, "/p")], HashMap::new(), anonymous_matchers);

        assert_eq!(
            policy.resolve(&Method::POST, "/p"),
            AuthRequirement::Platform
        );
        assert_eq!(policy.resolve(&Method::GET, "/p"), AuthRequirement::None);
    }

    #[test]
    fn platform_route_wins_over_an_authenticated_matcher_and_an_anonymous_proxy_route() {
        let mut route_matchers = HashMap::new();
        let mut authenticated = RouteMatcher::new();
        authenticated.insert("/calc/v1/health").unwrap();
        route_matchers.insert(Method::GET, authenticated);
        let registry = Arc::new(ProxyRegistry::new());
        registry.register(
            toolkit_gateway::GearName::from("calculator"),
            "calc-1",
            toolkit_gateway::Endpoint::parse("http://calculator:8080").unwrap(),
            vec![toolkit_gateway::RouteTemplate::new(
                Method::GET,
                "/calc/v1/health",
                false,
            )],
        );
        assert_eq!(
            registry.requires_auth(&Method::GET, "/calc/v1/health"),
            Some(false),
            "the proxy declares the route anonymous"
        );
        let mut platform: HashMap<Method, HashSet<String>> = HashMap::new();
        platform
            .entry(Method::GET)
            .or_default()
            .insert("/calc/v1/health".to_owned());

        let policy = GatewayRoutePolicy::new(
            Arc::new(route_matchers),
            Arc::new(HashMap::new()),
            false,
            Some(registry),
        )
        .with_platform_routes(Arc::new(platform));

        assert_eq!(
            policy.resolve(&Method::GET, "/calc/v1/health"),
            AuthRequirement::Platform,
            "neither the anonymous proxy entry nor the authenticated matcher relaxes it"
        );
    }

    fn request(method: Method, path: &str) -> axum::extract::Request {
        axum::extract::Request::builder()
            .method(method)
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    fn is_platform(policy: &GatewayRoutePolicy, method: Method, path: &str) -> bool {
        policy.requirement_of(&request(method, path)) == AuthRequirement::Platform
    }

    #[test]
    fn platform_resolution_keeps_an_explicit_head_ahead_of_its_get() {
        let mut anonymous_matchers = HashMap::new();
        let mut head = AnonymousRouteMatcher::new();
        head.insert("/b").unwrap();
        anonymous_matchers.insert(Method::HEAD, head);
        let policy = platform_policy(
            &[(Method::GET, "/a"), (Method::GET, "/b")],
            HashMap::new(),
            anonymous_matchers,
        );

        assert!(is_platform(&policy, Method::GET, "/a"));
        assert!(
            is_platform(&policy, Method::HEAD, "/a"),
            "HEAD inherits a platform GET"
        );
        assert!(
            !is_platform(&policy, Method::HEAD, "/b"),
            "an explicit anonymous HEAD is not overridden by its platform GET"
        );
        assert!(!is_platform(&policy, Method::GET, "/c"));
        assert!(!is_platform(&policy, Method::POST, "/a"));

        let none = platform_policy(&[], HashMap::new(), HashMap::new());
        assert!(!is_platform(&none, Method::GET, "/a"));
    }

    #[test]
    fn a_resolved_requirement_is_read_back_instead_of_resolved_again() {
        let policy = platform_policy(&[(Method::GET, "/a")], HashMap::new(), HashMap::new());
        let mut req = request(Method::GET, "/a");
        assert_eq!(policy.requirement_of(&req), AuthRequirement::Platform);

        req.extensions_mut()
            .insert(ResolvedRequirement(AuthRequirement::None));
        assert_eq!(
            policy.requirement_of(&req),
            AuthRequirement::None,
            "the outer layer's resolution is the one that holds"
        );
    }

    #[test]
    fn a_platform_template_does_not_capture_another_declared_route() {
        let mut route_matchers = HashMap::new();
        let mut authenticated = RouteMatcher::new();
        authenticated.insert("/items/special").unwrap();
        route_matchers.insert(Method::GET, authenticated);

        let policy = platform_policy(
            &[(Method::GET, "/items/{id}")],
            route_matchers,
            HashMap::new(),
        );

        assert_eq!(
            policy.resolve(&Method::GET, "/items/{id}"),
            AuthRequirement::Platform
        );
        assert_eq!(
            policy.resolve(&Method::GET, "/items/special"),
            AuthRequirement::Required,
            "the tenant route's own template must not match the platform pattern"
        );
    }

    #[test]
    fn head_resolves_as_get_unless_declared_itself() {
        let mut route_matchers = HashMap::new();
        let mut get_matcher = RouteMatcher::new();
        get_matcher.insert("/a").unwrap();
        get_matcher.insert("/b").unwrap();
        route_matchers.insert(Method::GET, get_matcher);
        let mut anonymous_matchers = HashMap::new();
        let mut head_matcher = AnonymousRouteMatcher::new();
        head_matcher.insert("/b").unwrap();
        anonymous_matchers.insert(Method::HEAD, head_matcher);

        let policy = build_test_policy(route_matchers, anonymous_matchers, false);

        assert_eq!(
            policy.resolve(&Method::HEAD, "/a"),
            AuthRequirement::Required,
            "HEAD served by an authenticated GET route must not bypass it"
        );
        assert_eq!(
            policy.resolve(&Method::HEAD, "/b"),
            AuthRequirement::None,
            "an explicit HEAD declaration keeps precedence"
        );
        assert_eq!(policy.resolve(&Method::HEAD, "/c"), AuthRequirement::None);
    }

    #[test]
    fn head_follows_an_anonymous_get_under_default_deny() {
        // axum serves HEAD through the GET handler, so HEAD takes the GET route's policy.
        let mut anonymous_matchers = HashMap::new();
        let mut get_matcher = AnonymousRouteMatcher::new();
        get_matcher.insert("/public").unwrap();
        anonymous_matchers.insert(Method::GET, get_matcher);

        let policy = build_test_policy(HashMap::new(), anonymous_matchers, true);

        assert_eq!(
            policy.resolve(&Method::HEAD, "/public"),
            AuthRequirement::None,
            "HEAD on an anonymous GET route is as anonymous as the GET"
        );
        assert_eq!(
            policy.resolve(&Method::HEAD, "/undeclared"),
            AuthRequirement::Required,
            "an undeclared HEAD keeps the default-deny requirement"
        );
    }

    #[test]
    fn different_methods_resolve_independently() {
        let mut route_matchers = HashMap::new();

        // GET /users is authenticated
        let mut get_matcher = RouteMatcher::new();
        get_matcher.insert("/user-management/v1/users").unwrap();
        route_matchers.insert(Method::GET, get_matcher);

        // POST /users is not in matchers
        let policy = build_test_policy(route_matchers, HashMap::new(), false);

        // GET should be authenticated
        let get_result = policy.resolve(&Method::GET, "/user-management/v1/users");
        assert_eq!(get_result, AuthRequirement::Required);

        // POST should be public (no requirement, require_auth_by_default=false)
        let post_result = policy.resolve(&Method::POST, "/user-management/v1/users");
        assert_eq!(post_result, AuthRequirement::None);
    }

    #[test]
    fn a_keyed_answer_is_kept_from_shared_caches_like_a_bearer_one() {
        let cases: &[(&[&str], &[&str])] = &[
            // Nothing said, or nothing that lets a shared cache store a bearer answer.
            (&[], &["private"]),
            (&[""], &["private"]),
            (&["max-age=60"], &["max-age=60, private"]),
            (&["no-cache"], &["no-cache, private"]),
            (
                &["max-age=60", "no-cache"],
                &["max-age=60, no-cache, private"],
            ),
            (
                &[r#"private="set-cookie, public""#],
                &[r#"private="set-cookie, public", private"#],
            ),
            (
                &[r#"ext="a\", public, \"b""#],
                &[r#"ext="a\", public, \"b", private"#],
            ),
            (&[r#"max-age=60, ext="a"#], &["private"]),
            // The handler decided: unchanged.
            (&[r#"ext="a\\", no-store"#], &[r#"ext="a\\", no-store"#]),
            (&["private"], &["private"]),
            (&["max-age=60, Private"], &["max-age=60, Private"]),
            (&["no-store"], &["no-store"]),
            (&["public, max-age=60"], &["public, max-age=60"]),
            (&["max-age=60", "s-maxage=5"], &["max-age=60", "s-maxage=5"]),
            (&["must-revalidate"], &["must-revalidate"]),
        ];
        for (given, expected) in cases {
            let mut headers = HeaderMap::new();
            for value in *given {
                headers.append(CACHE_CONTROL, HeaderValue::from_static(value));
            }
            keep_from_shared_caches(&mut headers);
            let got: Vec<_> = headers.get_all(CACHE_CONTROL).iter().collect();
            assert_eq!(got, *expected, "{given:?}");
        }
    }
}

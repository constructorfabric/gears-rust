//! Axum middleware for two-plane authentication.
//!
//! Two complementary middlewares:
//!
//! - [`security_context_middleware`] (**tenant plane**) extracts the bearer token from
//!   the incoming `Authorization` header and, on every non-anonymous route, re-validates
//!   it via an injected [`BearerAuthenticator`] — there is no trusted-peer fast path
//!   (zero-trust). On success the reconstructed [`SecurityContext`](toolkit_security::SecurityContext)
//!   is inserted into the request extensions for downstream handlers and the
//!   `AuthZ` resolver. A bearer on an anonymous route is ignored, never validated.
//! - [`internal_auth_middleware`] (**platform plane**) extracts the
//!   `X-ToolKit-Internal-Token` header and, if present, validates it via an
//!   injected [`InternalAuthenticator`], inserting [`PeerAuthenticated`] and a
//!   [`PlatformSecurityContext`] for workload-policy / platform handlers.
//!
//! **Middleware order:** install the stack with [`layer_route_auth`], which applies
//! [`route_auth_middleware`] (policy) → [`internal_auth_middleware`] →
//! [`security_context_middleware`] → [`platform_route_middleware`] (gate) → handler
//! (DESIGN § 3.2). Platform routes fail closed in [`security_context_middleware`] as well,
//! but only the helper guarantees the order, so prefer it over wiring the layers by hand. The two planes are
//! independent: each handles its own credential, and [`PeerAuthenticated`] is never a
//! prerequisite for JWT validation; [`security_context_middleware`] does not consult it.
//! A request carries one plane: [`route_auth_middleware`] refuses one presenting both
//! credentials and drops the credential a route's plane does not use ([`retain_route_plane`]).
//!
//! Routes that carry no tenant JWT are marked by [`route_auth_middleware`]: probes and
//! other anonymous routes with the [`AnonymousRoute`] request extension, platform-plane-only
//! handlers with [`RouteAuth::Platform`]; note this is distinct from `OperationSpec.exposed`, which controls
//! gateway registration. The concrete authenticator adapters are injected via
//! Axum state at the same layer.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Router,
    extract::{MatchedPath, Request, State},
    middleware::{Next, from_fn, from_fn_with_state},
    response::{IntoResponse, Response},
};
use http::{HeaderValue, Method, header::AUTHORIZATION};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::constants::INTERNAL_TOKEN_HEADER;
use toolkit_security::{
    AuthNError, BearerAuthenticator, CredentialHeader, DynBearerAuthenticator,
    DynInternalAuthenticator, InternalAuthNError, InternalAuthenticator, PeerAuthenticated,
    PlatformAuthEnforced, PlatformSecurityContext, SecurityContext,
};

/// Listener auth policy derived from `OperationSpec`, installed before both auth planes.
pub use toolkit_security::RouteAuth;

use crate::common::{BearerChallenge, append_bearer_challenge, policy_path};
use crate::security::{
    InternalTokenHttpError, InvalidCredentialHeader, SecurityContextHttpError, extract_bearer_http,
    extract_credential_header, extract_internal_token_http,
};
use secrecy::ExposeSecret;

/// Retry hint (seconds) advertised when the authentication backend is
/// temporarily unavailable, mirroring `api-gateway`'s authn middleware.
const AUTH_RETRY_AFTER_SECONDS: u64 = 5;

/// Public detail for an unexpected authentication-infrastructure failure,
/// mirroring `api-gateway`'s authn middleware. Carries no diagnostic specifics.
const AUTH_INFRA_FAILURE_DETAIL: &str = "authentication infrastructure failure";

/// Per-route marker indicating the route carries **no tenant JWT** and must not
/// require a [`SecurityContext`](toolkit_security::SecurityContext).
///
/// Inserted by the gear/bootstrap layer for routes that never carry an
/// `Authorization: Bearer` header — framework probe endpoints (`/healthz`,
/// `/readyz`), and platform-plane-only handlers that authenticate via
/// `X-ToolKit-Internal-Token` instead. When present, [`security_context_middleware`] lets
/// the request pass through with the anonymous context instead of returning `401`; a
/// presented `Authorization` header is ignored, not validated.
///
/// **Not the same as `OperationSpec.exposed`.** `exposed` controls whether
/// a route is registered in the gateway for external access; this marker
/// controls whether [`security_context_middleware`] requires a JWT. The two are
/// independent: most gateway-exposed routes DO carry a JWT and do NOT need this
/// marker; most probe routes are NOT gateway-exposed but DO need it.
#[derive(Clone, Copy, Debug)]
pub struct AnonymousRoute;

/// Auth by method and exact [`MatchedPath`] template; undeclared HEAD inherits GET.
#[derive(Clone, Debug, Default)]
pub struct RouteAuthPolicy {
    routes: HashMap<Method, HashMap<String, RouteAuth>>,
}

impl RouteAuthPolicy {
    /// Record `auth` for `method` on the path template `path`.
    pub fn insert(&mut self, method: Method, path: impl Into<String>, auth: RouteAuth) {
        self.routes
            .entry(method)
            .or_default()
            .insert(path.into(), auth);
    }

    /// The policy recorded for `method` on the matched path template `path`.
    #[must_use]
    pub fn resolve(&self, method: &Method, path: &str) -> Option<RouteAuth> {
        let lookup = |m: &Method| {
            self.routes
                .get(m)
                .and_then(|paths| paths.get(path))
                .copied()
        };
        lookup(method).or_else(|| {
            if *method == Method::HEAD {
                lookup(&Method::GET)
            } else {
                None
            }
        })
    }

    /// Methods declared on the path template `path`, sorted; `HEAD` when `GET` is declared.
    fn declared_methods(&self, path: &str) -> Vec<Method> {
        let mut methods: Vec<Method> = self
            .routes
            .iter()
            .filter(|(_, paths)| paths.contains_key(path))
            .map(|(method, _)| method.clone())
            .collect();
        if methods.contains(&Method::GET) && !methods.contains(&Method::HEAD) {
            methods.push(Method::HEAD);
        }
        methods.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        methods
    }

    /// `METHOD path` of every [`RouteAuth::Platform`] route, sorted.
    #[must_use]
    pub fn platform_routes(&self) -> Vec<String> {
        self.routes_with(RouteAuth::Platform)
    }

    /// `METHOD path` of every [`RouteAuth::Authenticated`] route, sorted.
    #[must_use]
    pub fn tenant_routes(&self) -> Vec<String> {
        self.routes_with(RouteAuth::Authenticated)
    }

    fn routes_with(&self, wanted: RouteAuth) -> Vec<String> {
        let mut routes: Vec<String> = self
            .routes
            .iter()
            .flat_map(|(method, paths)| {
                paths
                    .iter()
                    .filter(move |(_, auth)| **auth == wanted)
                    .map(move |(path, _)| format!("{method} {path}"))
            })
            .collect();
        routes.sort_unstable();
        routes
    }
}

/// What a listener does on the tenant plane.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum TenantPlane {
    /// Bearers are validated by this authenticator.
    Authenticator(DynBearerAuthenticator),
    /// No authenticator: tenant and unlisted routes that a handler serves are refused with
    /// `401` `TENANT_AUTH_NOT_CONFIGURED` rather than served unauthenticated. A path no route
    /// matches is `404` and a method undeclared on a declared path `405`, both answered
    /// without running a fallback or handler, since nothing could check them.
    Absent,
    /// Development only (`auth_disabled`): every non-platform route runs with the
    /// default tenant [`SecurityContext`], as the gateway does under `auth_disabled`.
    Disabled,
}

impl From<Option<DynBearerAuthenticator>> for TenantPlane {
    fn from(bearer: Option<DynBearerAuthenticator>) -> Self {
        bearer.map_or(Self::Absent, Self::Authenticator)
    }
}

impl FromIterator<(Method, String, RouteAuth)> for RouteAuthPolicy {
    fn from_iter<I: IntoIterator<Item = (Method, String, RouteAuth)>>(iter: I) -> Self {
        let mut policy = Self::default();
        for (method, path, auth) in iter {
            policy.insert(method, path, auth);
        }
        policy
    }
}

/// Layer the route policy, both auth planes and the platform gate onto `router` in the order
/// `cpt-cf-adr-two-plane-auth` requires: policy → platform plane → tenant plane → gate → handler.
///
/// Every plane fails closed. Platform routes are refused without an internal authenticator
/// (the gate guards every served route), and tenant and unlisted routes without a bearer
/// authenticator ([`TenantPlane::Absent`]). Both cases are logged as a warning here; a host
/// that serves declared tenant routes without a bearer authenticator should refuse to start
/// instead (see `RouteAuthPolicy::tenant_routes`).
pub fn layer_route_auth<S>(
    router: Router<S>,
    policy: RouteAuthPolicy,
    bearer: Option<DynBearerAuthenticator>,
    internal: Option<DynInternalAuthenticator>,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    layer_route_auth_with(router, policy, bearer.into(), internal)
}

/// [`layer_route_auth`] with an explicit [`TenantPlane`].
pub fn layer_route_auth_with<S>(
    router: Router<S>,
    policy: RouteAuthPolicy,
    tenant: TenantPlane,
    internal: Option<DynInternalAuthenticator>,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let platform_routes = policy.platform_routes();
    if internal.is_none() && !platform_routes.is_empty() {
        tracing::warn!(
            routes = ?platform_routes,
            "platform routes are served without an internal authenticator; every request \
             to them is refused with 401"
        );
    }
    // The gate runs on matched routes only, so a path nobody serves keeps its 404 instead
    // of becoming a 401. axum refuses a route layer on a router without routes, which has
    // no platform route to guard anyway.
    let has_routes = router.has_routes();
    let policy = Arc::new(policy);
    let mut router = if has_routes {
        router.route_layer(from_fn(platform_route_middleware))
    } else {
        router
    };
    router = match tenant {
        TenantPlane::Authenticator(bearer) => router.layer(from_fn_with_state(
            Arc::new(bearer),
            security_context_middleware::<DynBearerAuthenticator>,
        )),
        // A full layer, not a route layer: a route layer skips the router's fallback,
        // which would then serve unauthenticated.
        TenantPlane::Absent => {
            let tenant_routes = policy.tenant_routes();
            if !tenant_routes.is_empty() {
                tracing::warn!(
                    routes = ?tenant_routes,
                    reason = "TENANT_AUTH_NOT_CONFIGURED",
                    "tenant routes are served without a tenant authenticator; every request \
                     to them is refused with 401"
                );
            }
            router.layer(from_fn_with_state(
                Arc::clone(&policy),
                tenant_plane_absent_middleware,
            ))
        }
        TenantPlane::Disabled => {
            tracing::warn!(
                "tenant authentication is DISABLED on this listener (auth_disabled): every \
                 non-platform route runs with the default tenant SecurityContext. Development only."
            );
            let context = SecurityContext::builder()
                .subject_id(toolkit_security::constants::DEFAULT_SUBJECT_ID)
                .subject_tenant_id(toolkit_security::constants::DEFAULT_TENANT_ID)
                .build()
                .inspect_err(|err| {
                    tracing::error!(
                        error = %err,
                        "default tenant SecurityContext could not be built; non-platform \
                         routes answer 500"
                    );
                })
                .ok()
                .map(Arc::new);
            router.layer(from_fn_with_state(
                context,
                tenant_plane_disabled_middleware,
            ))
        }
    };
    if let Some(internal) = internal {
        router = router.layer(from_fn_with_state(
            Arc::new(internal),
            internal_auth_middleware::<DynInternalAuthenticator>,
        ));
    }
    router.layer(from_fn_with_state(policy, route_auth_middleware))
}

/// [`TenantPlane::Absent`]: refuse tenant and unlisted routes; anonymous and platform routes
/// are decided by their own plane. A request no route matches is answered `404`, and a method
/// undeclared on a declared path `405`, here, as the router would, without running the
/// fallback or any handler: whatever serves it is unchecked.
async fn tenant_plane_absent_middleware(
    State(policy): State<Arc<RouteAuthPolicy>>,
    request: Request,
    next: Next,
) -> Response {
    if request.extensions().get::<MatchedPath>().is_none() {
        tracing::debug!(
            method = %request.method(),
            route = matched_route(&request),
            reason = "TENANT_AUTH_NOT_CONFIGURED",
            "unmatched request answered 404 without running the fallback"
        );
        return http::StatusCode::NOT_FOUND.into_response();
    }
    let auth = request.extensions().get::<RouteAuth>().copied();
    if auth.is_none()
        && let Some(allowed) = declared_elsewhere(&policy, &request)
    {
        tracing::info!(
            method = %request.method(),
            route = matched_route(&request),
            reason = "TENANT_AUTH_NOT_CONFIGURED",
            "method undeclared on a declared route answered 405: no tenant authenticator \
             on this listener"
        );
        return method_not_allowed(&allowed);
    }
    match auth {
        Some(RouteAuth::Anonymous | RouteAuth::Platform) => next.run(request).await,
        Some(RouteAuth::Authenticated) | None => {
            tracing::info!(
                method = %request.method(),
                route = matched_route(&request),
                reason = "TENANT_AUTH_NOT_CONFIGURED",
                "tenant route refused: no tenant authenticator on this listener"
            );
            unauthenticated("TENANT_AUTH_NOT_CONFIGURED")
        }
    }
}

/// The methods declared on the request's path when its own method is not one of them.
fn declared_elsewhere(policy: &RouteAuthPolicy, request: &Request) -> Option<Vec<Method>> {
    let path = request.extensions().get::<MatchedPath>()?;
    let methods = policy.declared_methods(path.as_str());
    (!methods.is_empty()).then_some(methods)
}

/// `405` with the `Allow` header, as a router answers a method it does not serve.
fn method_not_allowed(allowed: &[Method]) -> Response {
    let allow = allowed
        .iter()
        .map(Method::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    (
        http::StatusCode::METHOD_NOT_ALLOWED,
        [(http::header::ALLOW, allow)],
    )
        .into_response()
}

/// [`TenantPlane::Disabled`]: the default tenant context on every non-platform route, as the
/// gateway does under `auth_disabled`. A synthetic tenant context is never put on a platform
/// route, where it could stand in for a platform caller. `context` is built once when the
/// layer is installed; `None` (a build failure, logged there) answers `500`.
async fn tenant_plane_disabled_middleware(
    State(context): State<Option<Arc<SecurityContext>>>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.extensions().get::<RouteAuth>() != Some(&RouteAuth::Platform) {
        let Some(context) = context else {
            return CanonicalError::internal(AUTH_INFRA_FAILURE_DETAIL)
                .create()
                .into_response();
        };
        request
            .extensions_mut()
            .insert(SecurityContext::clone(&context));
    }
    next.run(request).await
}

/// Install route policy outside both auth planes as a router layer; `MethodRouter` is too late.
/// Unlisted routes require a bearer. Anonymous routes get an anonymous
/// [`SecurityContext`] (the default tenant one under [`TenantPlane::Disabled`], as on the
/// gateway), and a presented bearer is ignored there, so handlers extracting
/// `Extension<SecurityContext>` work without credentials and without a tenant plane.
/// Applies [`retain_route_plane`] before either authenticator runs, treating an unlisted
/// route as [`RouteAuth::Authenticated`].
pub async fn route_auth_middleware(
    State(policy): State<Arc<RouteAuthPolicy>>,
    mut request: Request,
    next: Next,
) -> Response {
    let auth = request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|path| policy.resolve(request.method(), path.as_str()));
    if let Err(refusal) = retain_route_plane(auth.unwrap_or(RouteAuth::Authenticated), &mut request)
    {
        return refusal.into_response();
    }
    if let Some(auth) = auth {
        match auth {
            RouteAuth::Anonymous => {
                request.extensions_mut().insert(AnonymousRoute);
                request
                    .extensions_mut()
                    .insert(SecurityContext::anonymous());
            }
            RouteAuth::Authenticated | RouteAuth::Platform => {}
        }
        request.extensions_mut().insert(auth);
    }
    next.run(request).await
}

/// `401` `MIXED_CREDENTIALS` from [`retain_route_plane`]: a request carries one plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MixedCredentials;

impl MixedCredentials {
    /// The `401`'s machine-readable reason.
    pub const REASON: &'static str = "MIXED_CREDENTIALS";
}

impl IntoResponse for MixedCredentials {
    fn into_response(self) -> Response {
        unauthenticated(Self::REASON)
    }
}

/// Keep one plane per request, ahead of both authenticators.
///
/// A request presenting both an `Authorization` header and an `X-ToolKit-Internal-Token`
/// is refused on every route. Otherwise a lone credential of the other plane is dropped
/// unvalidated, together with any context already built from it: the bearer on a
/// [`RouteAuth::Platform`] route, the internal token on a [`RouteAuth::Authenticated`] one.
/// [`RouteAuth::Anonymous`] keeps a lone credential of either plane.
///
/// # Errors
/// [`MixedCredentials`] when both credentials are presented.
pub fn retain_route_plane(auth: RouteAuth, request: &mut Request) -> Result<(), MixedCredentials> {
    let headers = request.headers();
    if headers.contains_key(AUTHORIZATION) && headers.contains_key(INTERNAL_TOKEN_HEADER) {
        tracing::info!(
            method = %request.method(),
            route = matched_route(request),
            reason = MixedCredentials::REASON,
            "request refused: credentials of both auth planes"
        );
        return Err(MixedCredentials);
    }
    match auth {
        RouteAuth::Anonymous => {}
        RouteAuth::Authenticated => {
            request.headers_mut().remove(INTERNAL_TOKEN_HEADER);
            request.extensions_mut().remove::<PlatformSecurityContext>();
            request.extensions_mut().remove::<PeerAuthenticated>();
            request.extensions_mut().remove::<PlatformAdmitted>();
        }
        RouteAuth::Platform => {
            request.headers_mut().remove(AUTHORIZATION);
            request.extensions_mut().remove::<SecurityContext>();
        }
    }
    Ok(())
}

/// The matched route template, or the raw path before routing.
fn matched_route(request: &Request) -> &str {
    request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| request.uri().path(), MatchedPath::as_str)
}

/// Always install inside both auth planes; applies only to [`RouteAuth::Platform`].
/// Requires a validated platform caller; handlers receive `Extension<PlatformSecurityContext>`
/// and never a tenant [`SecurityContext`], since [`retain_route_plane`] drops the bearer.
/// An admitted request carries [`PlatformAdmitted`].
pub async fn platform_route_middleware(mut request: Request, next: Next) -> Response {
    if request.extensions().get::<RouteAuth>() == Some(&RouteAuth::Platform)
        && let Err(refusal) = admit_platform_request(&mut request)
    {
        return refusal.into_response();
    }
    next.run(request).await
}

/// Request extension proving that a platform gate admitted the request
/// ([`admit_platform_request`]); tenant-plane policy layers inside the gate,
/// such as scope enforcement, skip such a request. Only [`admit_platform_request`]
/// constructs it, and [`retain_route_plane`] removes it from a tenant route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformAdmitted(());

/// [`admit_platform`], and mark an admitted request with [`PlatformAdmitted`].
///
/// # Errors
/// [`PlatformRefusal`] for both credentials or without a validated platform caller.
pub fn admit_platform_request(request: &mut Request) -> Result<(), PlatformRefusal> {
    admit_platform(request)?;
    request.extensions_mut().insert(PlatformAdmitted(()));
    Ok(())
}

/// Canonical 401 refusal from [`admit_platform`], identified by [`Self::reason`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlatformRefusal {
    /// Both an `Authorization` header and an internal token were presented.
    MixedCredentials,
    /// An internal token was presented that no installed plane validated.
    UnverifiedInternalToken,
    /// No validated platform caller.
    MissingInternalToken,
}

impl PlatformRefusal {
    /// The `401`'s machine-readable reason.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::MixedCredentials => MixedCredentials::REASON,
            Self::UnverifiedInternalToken => "UNVERIFIED_INTERNAL_TOKEN",
            Self::MissingInternalToken => "MISSING_INTERNAL_TOKEN",
        }
    }
}

impl IntoResponse for PlatformRefusal {
    fn into_response(self) -> Response {
        unauthenticated(self.reason())
    }
}

/// Check platform admission, which only a validated internal token grants, and log
/// refusals at info. Refuses both credentials itself, so a stack without
/// [`retain_route_plane`] still carries one plane.
///
/// # Errors
/// [`PlatformRefusal`] for both credentials or without a validated platform caller.
pub fn admit_platform(request: &Request) -> Result<(), PlatformRefusal> {
    let headers = request.headers();
    let platform = request
        .extensions()
        .get::<PlatformSecurityContext>()
        .is_some_and(|ctx| !ctx.is_outbound_marker());
    let refusal =
        if headers.contains_key(AUTHORIZATION) && headers.contains_key(INTERNAL_TOKEN_HEADER) {
            PlatformRefusal::MixedCredentials
        } else if platform {
            return Ok(());
        } else if headers.contains_key(INTERNAL_TOKEN_HEADER) {
            PlatformRefusal::UnverifiedInternalToken
        } else {
            PlatformRefusal::MissingInternalToken
        };
    tracing::info!(
        method = %request.method(),
        route = matched_route(request),
        reason = refusal.reason(),
        "platform route refused"
    );
    Err(refusal)
}

/// Tenant-plane `SecurityContext` middleware.
///
/// Behaviour:
/// - On a protected route (no [`AnonymousRoute`] marker) the bearer is **always**
///   re-validated via the injected [`BearerAuthenticator`]; on success the
///   [`SecurityContext`](toolkit_security::SecurityContext) is inserted into request
///   extensions, and a missing or invalid `Authorization` header is rejected with `401`.
/// - An anonymous / system-only route (carrying the [`AnonymousRoute`] marker) ignores a
///   presented bearer and keeps the anonymous context, as the gateway does: an anonymous
///   operation's answer does not depend on the bearer. An internal token there is still
///   validated by [`internal_auth_middleware`] when it is installed.
/// - [`RouteAuth::Platform`] is never bearer-validated: it is admitted here as by
///   [`platform_route_middleware`], so it fails closed without the gate.
/// - A refused bearer is `401` with an RFC 6750 challenge; an unreachable
///   backend is `503`; any other unexpected authentication failure is `500`
///   (see [`authenticate_tenant_bearer`]).
///
/// Rejections are rendered as canonical RFC 9457 `application/problem+json`
/// responses (via [`CanonicalError`]) so they match the platform-wide error
/// contract; `instance` / `trace_id` enrichment is left to the outer canonical
/// error middleware installed at the gear/bootstrap layer.
///
/// The handler is generic over `A`; the concrete authenticator is supplied via
/// Axum state as `Arc<A>` at the gear/bootstrap layer.
pub async fn security_context_middleware<A>(
    State(authenticator): State<Arc<A>>,
    mut request: Request,
    next: Next,
) -> Response
where
    A: BearerAuthenticator + 'static,
{
    // The tenant plane has no say on a platform route; admitting here keeps it closed
    // without the gate.
    if request.extensions().get::<RouteAuth>() == Some(&RouteAuth::Platform) {
        return match admit_platform_request(&mut request) {
            Ok(()) => next.run(request).await,
            Err(refusal) => refusal.into_response(),
        };
    }
    // Anonymous routes keep the anonymous context whatever the caller presents.
    if request.extensions().get::<AnonymousRoute>().is_some() {
        return next.run(request).await;
    }

    match authenticate_tenant_bearer(authenticator.as_ref(), &mut request).await {
        Ok(()) => next.run(request).await,
        Err(refusal) => {
            log_backend_refusal(refusal);
            refusal.into_response()
        }
    }
}

/// The `OoP` listener's log line for an authenticator outcome. The neutral
/// [`BearerAuthenticator`] carries no diagnostics, so this generic line is the
/// only record of it; a malformed or missing bearer is a client error logged at
/// debug by [`authenticate_tenant_bearer`].
fn log_backend_refusal(refusal: TenantBearerRefusal) {
    match refusal {
        TenantBearerRefusal::MissingBearer
        | TenantBearerRefusal::InvalidBearer
        | TenantBearerRefusal::InvalidCredential
        | TenantBearerRefusal::ConflictingCredentials => {}
        TenantBearerRefusal::Rejected => {
            tracing::warn!("bearer token rejected: invalid or expired");
        }
        TenantBearerRefusal::Unavailable => {
            tracing::warn!("bearer token validation: authentication backend unavailable");
        }
        TenantBearerRefusal::Failed => {
            tracing::error!("bearer token validation: unexpected infrastructure failure");
        }
    }
}

/// Why [`authenticate_tenant_bearer`] or [`adopt_credential_header`] refused a
/// request, rendered by its [`IntoResponse`] as the canonical `problem+json` the gateway and the `OoP`
/// listeners answer with.
///
/// The credential refusals are `401` with an RFC 6750 `WWW-Authenticate`
/// challenge; a backend failure carries none, since a new token would not help.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TenantBearerRefusal {
    /// No `Authorization` header: `401` `MISSING_BEARER`, `Bearer realm="api"`.
    MissingBearer,
    /// A malformed `Authorization` input — duplicate fields, another scheme, an
    /// empty token or whitespace inside it: `401` `INVALID_BEARER`,
    /// `Bearer error="invalid_token"`.
    InvalidBearer,
    /// A malformed value in a declared [`CredentialHeader`] — duplicate fields, not ASCII,
    /// empty or whitespace inside it: `401` `INVALID_CREDENTIAL`,
    /// `Bearer error="invalid_token"`.
    InvalidCredential,
    /// A declared [`CredentialHeader`] beside an `Authorization` that is not the same
    /// bearer: `401` `CONFLICTING_CREDENTIALS`, `Bearer error="invalid_token"`.
    ConflictingCredentials,
    /// The authenticator rejected the token: `401` `AUTHN_FAILED`,
    /// `Bearer error="invalid_token"`.
    Rejected,
    /// The authentication backend is unavailable: `503` with `Retry-After`.
    Unavailable,
    /// Any other authentication-infrastructure failure: `500`.
    Failed,
}

impl IntoResponse for TenantBearerRefusal {
    fn into_response(self) -> Response {
        // Exhaustive on purpose: a new refusal must be given its wire answer.
        let (reason, challenge) = match self {
            Self::MissingBearer => ("MISSING_BEARER", BearerChallenge::NoCredentials),
            Self::InvalidBearer => ("INVALID_BEARER", BearerChallenge::InvalidToken),
            Self::InvalidCredential => ("INVALID_CREDENTIAL", BearerChallenge::InvalidToken),
            Self::ConflictingCredentials => {
                ("CONFLICTING_CREDENTIALS", BearerChallenge::InvalidToken)
            }
            Self::Rejected => ("AUTHN_FAILED", BearerChallenge::InvalidToken),
            Self::Unavailable => {
                return CanonicalError::service_unavailable()
                    .with_retry_after_seconds(AUTH_RETRY_AFTER_SECONDS)
                    .create()
                    .into_response();
            }
            Self::Failed => {
                return CanonicalError::internal(AUTH_INFRA_FAILURE_DETAIL)
                    .create()
                    .into_response();
            }
        };
        let mut response = unauthenticated(reason);
        append_bearer_challenge(&mut response, challenge);
        response
    }
}

/// Turn the credential in `header` into the request's `Authorization: Bearer`, so everything
/// after this sees one ordinary bearer and never `header`.
///
/// Only for a route that declares `header`, and before [`retain_route_plane`], which then
/// refuses the credential beside an internal token. Without `header` the request is left
/// untouched. Nothing is chosen between two credentials: an `Authorization` that is not
/// the same bearer, in any scheme or form, is refused. The value is never logged.
///
/// # Errors
/// [`TenantBearerRefusal::InvalidCredential`] for a malformed value and
/// [`TenantBearerRefusal::ConflictingCredentials`] for a different `Authorization`.
pub fn adopt_credential_header(
    header: CredentialHeader,
    request: &mut Request,
) -> Result<(), TenantBearerRefusal> {
    let refuse = |request: &Request, refusal, message: &'static str| {
        tracing::debug!(
            method = %request.method(),
            path = %policy_path(request),
            header = header.header_name(),
            "{message}"
        );
        Err(refusal)
    };
    let credential = match extract_credential_header(request.headers(), header) {
        Ok(Some(credential)) => credential,
        Ok(None) => return Ok(()),
        Err(InvalidCredentialHeader) => {
            return refuse(
                request,
                TenantBearerRefusal::InvalidCredential,
                "authentication failed: malformed credential header",
            );
        }
    };
    if request.headers().contains_key(AUTHORIZATION) {
        let same = extract_bearer_http(request.headers())
            .is_ok_and(|bearer| bearer.expose_secret() == credential.expose_secret());
        if !same {
            return refuse(
                request,
                TenantBearerRefusal::ConflictingCredentials,
                "authentication failed: conflicting credentials",
            );
        }
    } else {
        let Ok(mut bearer) =
            HeaderValue::try_from(format!("Bearer {}", credential.expose_secret()))
        else {
            return refuse(
                request,
                TenantBearerRefusal::InvalidCredential,
                "authentication failed: malformed credential header",
            );
        };
        bearer.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, bearer);
    }
    request.headers_mut().remove(header.header_name());
    Ok(())
}

/// Validate the request's tenant bearer with `authenticator` and insert the
/// reconstructed [`SecurityContext`] into its extensions.
///
/// The one tenant-plane check both the gateway and the `OoP` listeners run: the
/// receiving hop parses `Authorization` itself (a forwarded single bearer would
/// otherwise hide ambiguous headers) and re-validates the token, with no
/// trusted-peer fast path. A rejection is never anonymity, and an unavailable
/// backend is never a `401`. Neither the token nor backend diagnostics reach the
/// response.
///
/// Only the client-side outcomes (a missing or malformed bearer, success) are
/// logged here, at debug. The authenticator's own outcome is left to the
/// caller: the gateway's authenticator logs the resolver's detail, and the
/// `OoP` [`security_context_middleware`] logs a generic line for its neutral
/// authenticator, so each failure is logged once.
///
/// # Errors
/// [`TenantBearerRefusal`] when the bearer is missing, malformed or rejected,
/// or the backend fails.
pub async fn authenticate_tenant_bearer<A>(
    authenticator: &A,
    request: &mut Request,
) -> Result<(), TenantBearerRefusal>
where
    A: BearerAuthenticator,
{
    // `policy_path` allocates, so it is evaluated inside the `debug!` fields,
    // which `tracing` skips when the level is disabled.
    let presented = match extract_bearer_http(request.headers()) {
        Ok(presented) => presented,
        Err(SecurityContextHttpError::MissingAuthHeader) => {
            tracing::debug!(
                method = %request.method(),
                path = %policy_path(request),
                "authentication failed: missing bearer token"
            );
            return Err(TenantBearerRefusal::MissingBearer);
        }
        Err(SecurityContextHttpError::InvalidAuthHeader | SecurityContextHttpError::EmptyToken) => {
            tracing::debug!(
                method = %request.method(),
                path = %policy_path(request),
                "authentication failed: malformed bearer"
            );
            return Err(TenantBearerRefusal::InvalidBearer);
        }
    };
    match authenticator.authenticate(presented.expose_secret()).await {
        Ok(security_context) => {
            tracing::debug!(
                method = %request.method(),
                path = %policy_path(request),
                subject_id = %security_context.subject_id(),
                "authentication succeeded"
            );
            request.extensions_mut().insert(security_context);
            Ok(())
        }
        Err(err) => Err(bearer_refusal(&err)),
    }
}

/// Map a neutral [`AuthNError`] to its refusal. The token and any
/// provider-specific detail are never surfaced on the wire.
fn bearer_refusal(err: &AuthNError) -> TenantBearerRefusal {
    match err {
        // A reachable backend that rejected the token: the caller's credential
        // is bad (401).
        AuthNError::InvalidToken => TenantBearerRefusal::Rejected,
        // The backend could not be reached: surface 503 with a retry hint so
        // callers can distinguish "try later" from "your token is bad".
        AuthNError::Unavailable => TenantBearerRefusal::Unavailable,
        // `Other` (and, defensively, any future neutral variant) is an
        // unexpected authentication-infrastructure failure, not a bad
        // credential — surface 500 rather than blaming the caller. The
        // diagnostic detail is redacted on the wire by `CanonicalError`.
        // `AuthNError` is `#[non_exhaustive]`, so the wildcard is required.
        _ => TenantBearerRefusal::Failed,
    }
}

/// Build a canonical `Unauthenticated` (`401`) `problem+json` response with the
/// given machine-readable reason.
fn unauthenticated(reason: &str) -> Response {
    CanonicalError::unauthenticated()
        .with_reason(reason)
        .create()
        .into_response()
}

/// Platform-plane internal-auth middleware.
///
/// Behaviour:
/// - When an `X-ToolKit-Internal-Token` header is present, it is validated via
///   the injected [`InternalAuthenticator`]; on success [`PeerAuthenticated`]
///   and a [`PlatformSecurityContext`] are inserted into request extensions.
/// - When the header is **absent**, the request passes through unchanged
///   (permissive): user-only endpoints do not require a system credential, and
///   the tenant plane is enforced independently by [`security_context_middleware`].
/// - When the header is present but **invalid/empty**, or validation fails, the
///   request is **rejected** — so an invalid SA token is turned away before
///   [`security_context_middleware`] (and any handler) runs.
///
/// Installing the middleware means platform auth is active on the listener, so
/// it stamps [`PlatformAuthEnforced`] on every request it forwards — the
/// posture signal a handler uses to fail closed on an anonymous caller (see
/// that type).
///
/// This sets workload-policy state only; it **never** skips or substitutes for
/// tenant-plane JWT validation. Install this layer so it runs **before**
/// [`security_context_middleware`] (DESIGN § 3.2).
///
/// Rejections are rendered as canonical RFC 9457 `application/problem+json`:
/// an invalid credential is `401`, an unreachable validation backend is `503`,
/// and any other unexpected failure is `500`.
///
/// The handler is generic over `A`; the concrete validator (K8s `TokenReview`
/// in the first phase) is supplied via Axum state as `Arc<A>` at the
/// gear/bootstrap layer.
pub async fn internal_auth_middleware<A>(
    State(authenticator): State<Arc<A>>,
    mut request: Request,
    next: Next,
) -> Response
where
    A: InternalAuthenticator + 'static,
{
    // Stamp the posture marker before token extraction, so it rides every
    // request this active listener forwards regardless of the token outcome.
    request.extensions_mut().insert(PlatformAuthEnforced);

    match extract_internal_token_http(request.headers()) {
        Ok(token) => match authenticator.authenticate(token.expose_secret()).await {
            Ok(identity) => {
                request.extensions_mut().insert(PeerAuthenticated {
                    name: identity.peer_name().to_owned(),
                });
                request
                    .extensions_mut()
                    .insert(PlatformSecurityContext::new(identity));
                next.run(request).await
            }
            Err(err) => internal_authn_error_to_response(&err),
        },
        // No system credential presented: permissive — user-only endpoints do
        // not require one, and the tenant plane is enforced separately.
        Err(InternalTokenHttpError::MissingHeader) => next.run(request).await,
        // A credential was presented but is malformed: reject before the
        // tenant plane runs.
        Err(InternalTokenHttpError::InvalidHeader | InternalTokenHttpError::EmptyToken) => {
            unauthenticated("INVALID_INTERNAL_TOKEN")
        }
    }
}

/// Map a neutral [`InternalAuthNError`] to a canonical `problem+json` response.
///
/// The token and any provider-specific detail are never surfaced on the wire.
fn internal_authn_error_to_response(err: &InternalAuthNError) -> Response {
    match err {
        // A reachable backend that rejected the credential: it is bad (401).
        InternalAuthNError::InvalidToken => {
            tracing::warn!("internal token rejected: invalid or expired credential");
            unauthenticated("INTERNAL_AUTH_FAILED")
        }
        // The validation backend (e.g. K8s TokenReview) was unreachable: 503.
        InternalAuthNError::Unavailable => {
            tracing::warn!("internal token validation: authentication backend unavailable");
            CanonicalError::service_unavailable()
                .with_retry_after_seconds(AUTH_RETRY_AFTER_SECONDS)
                .create()
                .into_response()
        }
        // `Other` (and, defensively, any future neutral variant) is an
        // unexpected infrastructure failure — surface 500. `InternalAuthNError`
        // is `#[non_exhaustive]`, so the wildcard is required.
        _ => {
            tracing::error!("internal token validation: unexpected infrastructure failure");
            CanonicalError::internal(AUTH_INFRA_FAILURE_DETAIL)
                .create()
                .into_response()
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "auth_tests.rs"]
mod tests;

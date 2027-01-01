use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::body::Body;
use crate::{
    ConfigurationRevision, CreateRouteRequest, CreateUpstreamRequest, ListQuery, ResolvedTarget,
    Revision, Route, UpdateRouteRequest, UpdateUpstreamRequest, Upstream,
};

// ---------------------------------------------------------------------------
// Proxy types
// ---------------------------------------------------------------------------

/// Distinguishes gateway-originated errors from upstream-originated errors.
///
/// Available on proxy responses via `resp.extensions().get::<ErrorSource>()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSource {
    Gateway,
    Upstream,
}

impl ErrorSource {
    /// Returns a lowercase string representation for use in headers.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gateway => "gateway",
            Self::Upstream => "upstream",
        }
    }
}

/// Marks a proxy response whose body the gateway cut at a limit.
///
/// Set on the upstream's non-101 answer to a WebSocket upgrade when its body
/// exceeds the gateway's `websocket_rejection_body_limit_bytes` (64 KiB by
/// default): the body holds the first `limit` bytes and `Content-Length`
/// says so. REST callers see the same as
/// [`BODY_TRUNCATED_HEADER`](crate::BODY_TRUNCATED_HEADER)` : true`.
/// Available via `resp.extensions().get::<BodyTruncated>()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BodyTruncated {
    /// The limit the body was cut at, in bytes.
    pub limit: usize,
}

impl BodyTruncated {
    /// A body cut at `limit` bytes.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self { limit }
    }
}

/// The configuration revision a proxy call relies on.
///
/// Put it into the extensions of the request passed to
/// [`ServiceGatewayClientV1::proxy_request`] to run the call only if the
/// gateway still selects the configuration
/// [`ServiceGatewayClientV1::resolve_proxy_target`] answered with. See
/// "Expected revision" there.
///
/// Request extensions exist only in process. The gateway's own client passes
/// this one to the proxy; an implementation of [`ServiceGatewayClientV1`]
/// that sends the request over a network must not drop it silently, or the
/// call runs unguarded: until it can carry the revision, it has to refuse a
/// request that has this extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedRevision(pub ConfigurationRevision);

// ---------------------------------------------------------------------------
// Service trait
// ---------------------------------------------------------------------------

/// Public API trait for the Outbound API Gateway (Version 1).
///
/// All fallible methods return `Result<_, CanonicalError>` — the platform's
/// canonical error type — so consumers can propagate or wrap failures
/// uniformly across SDKs.
///
/// For flat typed dispatch on common failure modes, project at the call
/// site via [`crate::ServiceGatewayError::from`]:
///
/// ```ignore
/// // Path A: propagate canonical (default; lossless, uniform across SDKs)
/// let upstream = gw.get_upstream(ctx, id).await?;
///
/// // Path B: project to typed for flat dispatch
/// let upstream = gw.get_upstream(ctx, id).await
///     .map_err(oagw_sdk::ServiceGatewayError::from)?;
/// ```
///
/// The projection is infallible (`From<CanonicalError>` lands in
/// [`crate::ServiceGatewayError::Other`] for unmodeled categories). See
/// [`crate::error`] for the disposition reference and the typed
/// sub-enums in [`crate::field`], [`crate::reason`], [`crate::gts`].
#[async_trait]
pub trait ServiceGatewayClientV1: Send + Sync {
    // -- Upstream CRUD --

    /// Create an upstream. Needs `create` on `gts.cf.core.oagw.upstream.v1~`
    /// in the caller's tenant; a refusal is `PermissionDenied` (403).
    async fn create_upstream(
        &self,
        ctx: SecurityContext,
        req: CreateUpstreamRequest,
    ) -> Result<Upstream, CanonicalError>;

    /// Get an upstream of the caller's tenant. Needs `read` on it; a
    /// refusal is `PermissionDenied` (403).
    async fn get_upstream(
        &self,
        ctx: SecurityContext,
        id: Uuid,
    ) -> Result<Upstream, CanonicalError>;

    /// Get the upstream the caller's own tenant holds under `alias`, enabled
    /// or not. The row is returned as stored: ancestors are neither searched
    /// nor merged in. To see what a proxy call would use, call
    /// [`Self::resolve_proxy_target`].
    ///
    /// The alias is compared the way it is stored: letter case and a
    /// trailing dot do not matter.
    ///
    /// # Errors
    ///
    /// - `PermissionDenied` (403) without `read` on the upstream found, as for
    ///   [`Self::get_upstream`]; `read` on that one upstream is enough.
    /// - `NotFound` when the tenant has no upstream under `alias`, also when
    ///   an ancestor has one. Only a caller with `read` on the tenant's
    ///   upstreams in general is told so; any other gets `PermissionDenied`,
    ///   which does not reveal whether the alias exists.
    async fn get_upstream_by_alias(
        &self,
        ctx: SecurityContext,
        alias: &str,
    ) -> Result<Upstream, CanonicalError>;

    /// List the caller's tenant's upstreams. Needs `read` on
    /// `gts.cf.core.oagw.upstream.v1~`; a refusal is `PermissionDenied` (403).
    async fn list_upstreams(
        &self,
        ctx: SecurityContext,
        query: &ListQuery,
    ) -> Result<Vec<Upstream>, CanonicalError>;

    /// Replace an upstream. Needs `override` on it (not `read`); a refusal is
    /// `PermissionDenied` (403).
    ///
    /// With an
    /// [`expected_revision`](crate::UpdateUpstreamRequestBuilder::expected_revision)
    /// that is not the stored one, nothing changes and the error is
    /// `FailedPrecondition` with a [`crate::precondition::VERSION`] violation.
    async fn update_upstream(
        &self,
        ctx: SecurityContext,
        id: Uuid,
        req: UpdateUpstreamRequest,
    ) -> Result<Upstream, CanonicalError>;

    /// Delete an upstream and its routes. Needs `delete` on it; a refusal is
    /// `PermissionDenied` (403).
    ///
    /// `expected_revision` limits the delete to that revision of the
    /// upstream, refused as for [`Self::update_upstream`]; `None` deletes
    /// whatever is stored. Writes to its routes do not change the upstream's
    /// revision.
    async fn delete_upstream(
        &self,
        ctx: SecurityContext,
        id: Uuid,
        expected_revision: Option<Revision>,
    ) -> Result<(), CanonicalError>;

    // -- Route CRUD --

    /// Create a route. Needs `create` on `gts.cf.core.oagw.route.v1~` in the
    /// caller's tenant; a refusal is `PermissionDenied` (403).
    async fn create_route(
        &self,
        ctx: SecurityContext,
        req: CreateRouteRequest,
    ) -> Result<Route, CanonicalError>;

    /// Get a route of the caller's tenant. Needs `read` on it; a refusal is
    /// `PermissionDenied` (403).
    async fn get_route(&self, ctx: SecurityContext, id: Uuid) -> Result<Route, CanonicalError>;

    /// List the caller's tenant's routes. Needs `read` on
    /// `gts.cf.core.oagw.route.v1~`; a refusal is `PermissionDenied` (403).
    async fn list_routes(
        &self,
        ctx: SecurityContext,
        upstream_id: Option<Uuid>,
        query: &ListQuery,
    ) -> Result<Vec<Route>, CanonicalError>;

    /// Replace a route. Needs `override` on it (not `read`); a refusal is
    /// `PermissionDenied` (403). A stale
    /// [`expected_revision`](crate::UpdateRouteRequestBuilder::expected_revision)
    /// is refused as for [`Self::update_upstream`].
    async fn update_route(
        &self,
        ctx: SecurityContext,
        id: Uuid,
        req: UpdateRouteRequest,
    ) -> Result<Route, CanonicalError>;

    /// Delete a route. Needs `delete` on it; a refusal is
    /// `PermissionDenied` (403). `expected_revision` works as for
    /// [`Self::delete_upstream`].
    async fn delete_route(
        &self,
        ctx: SecurityContext,
        id: Uuid,
        expected_revision: Option<Revision>,
    ) -> Result<(), CanonicalError>;

    // -- Resolution --

    /// Resolve the effective (hierarchy-merged) upstream and matched route for
    /// the given alias, HTTP method, and path — without executing the proxy
    /// pipeline (no auth, rate-limiting, or forwarding).
    ///
    /// Applies alias shadowing and returns the merged configuration, for
    /// diagnostics and config preview. The path is matched in the form the
    /// proxy matches it in.
    ///
    /// The upstream's `rate_limit` is the tenant-merged upstream limit; the
    /// route's is the route's own. The proxy checks each on its own bucket.
    /// When the route shadows an ancestor's route for the same request, the
    /// proxy also checks that route's enforced rate limit on that route's
    /// bucket; it is not part of the answer. The enforced plugins of such a
    /// route are in the upstream's `plugins`.
    ///
    /// The answer's `revision` identifies the configuration: put it into a
    /// proxy call as [`ExpectedRevision`] to run the call only if the
    /// configuration is still the same. [`ResolvedTarget::revision`] says
    /// which rows it covers.
    ///
    /// # Errors
    ///
    /// - `PermissionDenied` (403) without `read` on upstreams in the
    ///   caller's tenant (checked first), on the upstreams of every tenant
    ///   in its chain (any of them may contribute merged settings), on the
    ///   returned route, or on an ancestor route the returned route shadows
    ///   at least one of whose enforced plugins the answer carries.
    /// - `InvalidArgument` (400) for a path the proxy would reject: an
    ///   encoded dot-segment, a `;` path parameter, a stray `%`.
    /// - `NotFound` when no upstream or route matches.
    async fn resolve_proxy_target(
        &self,
        ctx: SecurityContext,
        alias: &str,
        method: &str,
        path: &str,
    ) -> Result<ResolvedTarget, CanonicalError>;

    // -- Proxy --

    /// Execute the full proxy pipeline: resolve -> auth -> rate-limit -> forward -> respond.
    ///
    /// The request URI must follow `/{alias}/{path_suffix}?query` convention.
    /// `ErrorSource` is available on the response via `resp.extensions().get::<ErrorSource>()`.
    ///
    /// # Protocol mapping
    ///
    /// All three protocols map to `Request<Body> → Response<Body>`:
    ///
    /// | Protocol  | Request Body          | Response Body                          |
    /// |-----------|-----------------------|----------------------------------------|
    /// | HTTP      | `Body::Bytes`/`Empty` | `Body::Bytes`/`Stream`                 |
    /// | SSE       | `Body::Bytes`/`Empty` | `Body::Stream`                         |
    /// | WebSocket | ignored (`Empty`)     | 101 with `Body::Empty`; session in the extensions |
    ///
    /// # WebSocket
    ///
    /// A request with `Upgrade: websocket` and `Connection: Upgrade` is a
    /// handshake: build it with [`crate::ws::WebSocketHandshake::request`].
    /// It goes through the same pipeline as an HTTP call (authorization,
    /// secrets, signing over an empty body, plugins, rate limit, circuit
    /// breaker, guards) and goes out without a body.
    ///
    /// - The upstream's `101` returns `101` with `Body::Empty`, the upstream's
    ///   `Sec-WebSocket-*` headers and the session in the extensions. Take it
    ///   once with [`crate::ws::WebSocketHandshake::into_stream`] (checks
    ///   `Sec-WebSocket-Accept`), [`crate::WebSocketStream::from_response`]
    ///   or [`crate::ws::WebSocketTunnel::from_response`] (these two do not
    ///   check `Sec-WebSocket-Accept`). The session runs from the 101 on: it
    ///   is counted, its WebSocket idle timeout runs and the gateway sends
    ///   Close 1001 when it stops, taken or not. Once taken, the gateway
    ///   relays it with [`crate::ws::TUNNEL_BUFFER_BYTES`] buffered in each
    ///   direction. Dropping the response untaken ends the session at once;
    ///   dropping the tunnel or both stream halves ends it after what was
    ///   already written reached the upstream, at the latest after the
    ///   gateway's `websocket_close_timeout_secs` (5 s by default), even when
    ///   the upstream stopped reading. The gateway's Close 1001 is best
    ///   effort, bounded by the same timeout; the end reason is reported
    ///   either way.
    /// - Any other upstream answer returns `Ok` with the upstream's status,
    ///   headers and a body of at most `websocket_rejection_body_limit_bytes`
    ///   (64 KiB by default; a longer body is cut and marked with
    ///   [`BodyTruncated`]), and [`ErrorSource::Upstream`].
    /// - A refusal by the gateway itself (authorization, rate limit, guard,
    ///   timeout) is an `Err` as for HTTP.
    ///
    /// # Expected revision
    ///
    /// With an [`ExpectedRevision`] in the request extensions the call runs
    /// only if the configuration the gateway selects for it has that
    /// revision. Otherwise it fails with `FailedPrecondition` (400) and one
    /// violation of type [`crate::precondition::VERSION`] whose subject is
    /// the alias: resolve again, then decide. The check comes after the
    /// caller's authorization and route resolution, and before the
    /// credential is read, a rate limit is charged or anything is sent.
    /// Without the extension nothing is checked.
    ///
    /// The comparison is exact on one replica. Across replicas it is
    /// eventual: a replica that has not yet seen a write selects, and
    /// accepts the revision of, the configuration from before it.
    ///
    /// ```ignore
    /// let target = gw.resolve_proxy_target(ctx.clone(), "openai", "POST", "/v1/chat").await?;
    /// request.extensions_mut().insert(ExpectedRevision(target.revision));
    /// let response = gw.proxy_request(ctx, request).await?;
    /// ```
    async fn proxy_request(
        &self,
        ctx: SecurityContext,
        req: http::Request<Body>,
    ) -> Result<http::Response<Body>, CanonicalError>;
}

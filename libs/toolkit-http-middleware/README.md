# cf-gears-toolkit-http-middleware

Server-side HTTP middleware for ToolKit, built on axum and tower.

This crate is the shared home for all of ToolKit's server-side HTTP middleware,
so gears install the same inbound layers from one place rather than each
maintaining their own.

## What it does

- **Two-plane authentication** as axum layers:
  - `security_context_middleware` (tenant plane) — re-validates the bearer token via
    an injected `BearerAuthenticator` on every non-anonymous route and inserts a
    `SecurityContext`; a bearer on an anonymous route is ignored
  - `internal_auth_middleware` (platform plane) — validates the
    `X-ToolKit-Internal-Token` via an injected `InternalAuthenticator` and inserts
    a `PlatformSecurityContext` plus `PeerAuthenticated`
- Header extractors for `Authorization: Bearer` and `X-ToolKit-Internal-Token`
- `AnonymousRoute` marker so routes that carry no JWT pass through without `401`
- Per-route policy for gear listeners: `RouteAuthPolicy` + `route_auth_middleware`
  select auth before both planes (anonymous routes get an anonymous `SecurityContext`).
  A request carries one plane: `retain_route_plane` refuses one presenting both an
  `Authorization` header and an internal token with `401` `MIXED_CREDENTIALS`, on every
  route, and drops a lone credential of the other plane unvalidated — the bearer on a
  platform route, the internal token on an authenticated or unlisted one.
  `platform_route_middleware` requires a validated internal token; `security_context_middleware`
  applies the same admission, so a platform route fails closed even without the gate.
  `layer_route_auth` installs all four layers in the required order — prefer it over wiring
  them by hand
- Renders rejections as canonical RFC 9457 `application/problem+json`
- **Ingress observability**, installed by the `api-gateway` gear and the OoP server
  alike through `ObservabilityLayers`:
  - `request_id` — replaces an inbound `x-request-id` that is not 1 to 128 bytes of
    `[A-Za-z0-9._:-]` (or is repeated), mints one when the request has none, echoes it on the
    response, stores it as `XRequestId` and scopes it for outbound `toolkit-http` calls
  - `access_log` — one `access_log` record per request, emitted once the body is sent
  - `http_metrics` (feature `otel`) — `http.server.request.duration` and
    `http.server.active_requests` with `http.request.method`, `http.route` and
    `http.response.status_code`; the instrumentation scope is the serving gear's name

## What it does NOT do

- Run an HTTP server — consumers own the server and router
- Provide the concrete authenticators — they are injected via axum state at the
  gear/bootstrap layer
- Outbound HTTP requests — that is `cf-gears-toolkit-http` (the client crate)

## Usage

```rust
use axum::{Router, routing::get};
use toolkit_http_middleware::{RouteAuth, RouteAuthPolicy, layer_route_auth};

// `bearer` and `internal` are `Option<DynBearerAuthenticator>` /
// `Option<DynInternalAuthenticator>` adapters, supplied at the bootstrap layer.
let policy: RouteAuthPolicy = [(http::Method::GET, "/widgets".to_owned(), RouteAuth::Authenticated)]
    .into_iter()
    .collect();
let router = layer_route_auth(
    Router::new().route("/widgets", get(list_widgets)),
    policy,
    bearer,
    internal,
);
```

The observability layers wrap the host's own layers and its request-span layer:

```rust
use std::sync::Arc;
use toolkit_http_middleware::{HttpMetrics, ObservabilityLayers};

let layers = ObservabilityLayers::new()
    .with_metrics(Arc::new(HttpMetrics::new("my-gear", ""))); // `otel` feature
let router = layers.layer_in_span(router); // push request id -> access log -> metrics
let router = router.layer(request_span_layer); // the `http_request` span
let router = ObservabilityLayers::layer_edge(router); // set + propagate `x-request-id`
```

## License

Apache-2.0

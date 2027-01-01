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
- One tenant bearer check for every host: `authenticate_tenant_bearer` runs the injected
  `BearerAuthenticator`, inserts the `SecurityContext`, and on refusal returns a
  `TenantBearerRefusal` whose response is the same at the API Gateway and an OoP listener:
  - no or malformed bearer: `401` `MISSING_BEARER` / `INVALID_BEARER`, with
    `WWW-Authenticate: Bearer realm="api"` or `Bearer error="invalid_token"`
  - `x-api-key` malformed, or beside a different `Authorization`, on a gateway route that
    declares it: `401` `INVALID_CREDENTIAL` / `CONFLICTING_CREDENTIALS` with
    `Bearer error="invalid_token"`
  - a bearer AuthN rejects: `401` `AUTHN_FAILED` with `Bearer error="invalid_token"`
  - AuthN unavailable: `503` with `Retry-After: 5`; any other AuthN failure: `500`; neither
    carries a challenge
  - platform-plane, mixed-credential and configuration refusals carry no challenge
- `adopt_credential_header` turns a declared `CredentialHeader` (`x-api-key`) into the request's
  `Authorization: Bearer`. The API Gateway calls it before `retain_route_plane` on routes that
  declare the header; `layer_route_auth` does not, so OoP listeners stay bearer-only
- `admit_platform_request` validates the internal token and marks the request
  `PlatformAdmitted`; scope enforcement lets a marked request through
- Gateway-grade layers that take neutral inputs, so they do not depend on `toolkit`:
  - `scope_enforcement` — `ScopeEnforcementRules::new(enabled, &[ScopeRule])`, `403`
    `insufficient_scope` with its challenge
  - `throttling` — per-route rate and in-flight limits from `ThrottledRoute` +
    `ThrottlingSettings`; the zone config types (`RateLimitZone`, `InFlightLimitZone`, …)
    live here. Keys: `identity`, `tenant`, `ip`, `instance` (one budget per process).
    `ServiceRateLimits` gives the same zones to a gear's service layer, so REST and
    in-process calls spend one budget; a zone has one enforcement point per process
    (see the [`api-gateway` README](../../gears/system/api-gateway/README.md#rate-limits))
  - `mime_validation`, `license_validation` — maps built from `(method, path, …)` tuples
  - `client_ip`, `common` (path resolution,
    bearer challenges), `errors` (the gateway's canonical error resources)
- Renders rejections as canonical RFC 9457 `application/problem+json`
- **Ingress observability**, installed by the `api-gateway` gear and the OoP server
  alike through `ObservabilityLayers`:
  - `request_id` — replaces an inbound `x-request-id` that is not 1 to 128 bytes of
    `[A-Za-z0-9._:-]` (or is repeated), mints one when the request has none, echoes it on the
    response, stores it as `XRequestId` and scopes it for outbound `toolkit-http` calls in the same task
  - `access_log` — one `access_log` record per request, when the body completes, errors or is dropped
  - `http_metrics` — `http.server.active_requests` has only `http.request.method`.
    `http.server.request.duration` also has `http.route` and `http.response.status_code`.
    The instrumentation scope is the serving gear's name.
  - `observability::HealthProbe` — the gateway marks only its built-in probes before merging
    them with gear routes. Their `GET` and implicit `HEAD` skip access logs and metrics.
    An explicit gear `HEAD` at the same path stays observable, including raw Axum routes.

## What it does NOT do

- Run an HTTP server — consumers own the server and router
- Provide the concrete authenticators — they are injected via axum state at the
  gear/bootstrap layer
- Outbound HTTP requests — that is `cf-gears-toolkit-http` (the client crate)
- Gateway-only policy: CORS and preflight handling, the gateway's route policy
  (`matchit` patterns over `OperationSpec`s and the proxy registry,
  `require_auth_by_default`), and the projections of gateway config and specs into the
  neutral inputs above stay in `cf-gears-api-gateway`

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
use axum::middleware::from_fn;
use toolkit_http_middleware::{ObservabilityLayers, http_metrics::{HttpMetrics, propagate_matched_path}};

let router = router.route_layer(from_fn(propagate_matched_path));

let layers = ObservabilityLayers::new()
    .with_metrics(Arc::new(HttpMetrics::new("my-gear", "")));
let router = layers.layer(router, request_span_layer);
```

## License

Apache-2.0

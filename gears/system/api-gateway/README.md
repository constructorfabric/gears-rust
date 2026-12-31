# API Gateway Gear

HTTP gateway gear that owns the Axum router and collects typed operation specs to emit a single OpenAPI document.

## Overview

The `cf-gears-api-gateway` crate provides:

- HTTP server host for REST APIs
- Operation registration via `toolkit::api::OperationBuilder`
- OpenAPI document aggregation

## Configuration

```yaml
gears:
  api-gateway:
    config:
      bind_addr: "127.0.0.1:8086"
      enable_docs: true
      cors_enabled: false
      auth_disabled: false
      defaults:
        body_limit_bytes: 16777216  # 16 MiB (default)
        # max_body_limit_bytes: 2147483648  # lets operations raise their limit up to this
        request_timeout: 30s        # default
        # max_request_timeout: 2m   # optional upper bound for route declarations
```

### AuthN resolver

The gateway obtains `AuthNResolverApi` in `post_init`, after ToolKit registers local
providers and remote clients. The middleware calls the SDK's `bearer::authenticate_bearer`
and maps its failures to HTTP responses, including bearer challenges and retry headers. A linked
resolver takes precedence. Without one, configure the outbound workload credential
in `oop_http.internal_auth` and run a resolver with `rest.enabled: true` in the
directory. See the [Flight Control example](../../../apps/cf-gears-flight-control/README.md#remote-authn-at-the-gateway).

### Credential from `x-api-key`

The gateway reads the tenant credential from `Authorization: Bearer`. An operation declared with
`.authenticated_accepting(CredentialHeader::XApiKey)` also accepts it from `x-api-key`; every other
operation ignores that header as a credential and passes it on like any other. For an out-of-process gear
the declaration comes from its OpenAPI document, as an `apiKey` alternative of its own in the operation's
`security`.

On a declaring operation the gateway turns the value into an ordinary bearer before it authenticates, so the
handler or the upstream gear sees one `Authorization: Bearer` and no `x-api-key`. The AuthN plugin receives
the value unchanged and must be configured to accept it. Every refusal below is a `401`:

| Request | Reason |
|---------|--------|
| neither header | `MISSING_BEARER` |
| `x-api-key` duplicated, empty, not ASCII or with whitespace inside | `INVALID_CREDENTIAL` |
| `x-api-key` beside an `Authorization` that is not the same bearer | `CONFLICTING_CREDENTIALS` |
| `x-api-key` beside `X-ToolKit-Internal-Token` | `MIXED_CREDENTIALS` |
| a value the AuthN plugin rejects | `AUTHN_FAILED` |

The value is never logged. With `auth_disabled: true` the first and last rows do not apply; the others still do.

Shared caches do not store the answer to a request with `Authorization`, but do not know `x-api-key`. The
gateway therefore adds `Cache-Control: private` to the answer to a request that carried it, unless the handler
already set `private`, `no-store`, `public`, `s-maxage` or `must-revalidate`. A handler that sets one of the last
three lets a shared cache serve one caller's answer to another. A `401` for the credential itself or a `504` for
the request deadline can come without the header: caches do not store those statuses unless the answer allows it.

For browser clients with `cors_enabled`, a `cors.allowed_headers` list must name `x-api-key`; the default
allows any header.

### Request body limits

`defaults.body_limit_bytes` is the transport limit for operations that declare
none and the default extractor limit. The in-process API gateway uses
`OperationBuilder::max_request_body(bytes)` to set the transport limit for a
registered HTTP method and path; a HEAD request with no HEAD operation of its
own gets the GET operation's limit. A declaration above
`defaults.max_body_limit_bytes` is capped to it with a warning at startup. Unset,
that cap is `defaults.body_limit_bytes`, so raising a limit needs the operator
to set it; when set, it must be at least `defaults.body_limit_bytes`. The
gateway logs every raised limit at startup. Requests with
a declared length over the applicable limit receive HTTP 413 before the handler
runs. Bodies with no declared length are counted as the handler consumes them.

Extractors such as `Json`, `Bytes`, and `Multipart` also enforce Axum's
extractor limit. To change it for a route, use `.body_limit(bytes, registry)`.
A body must fit both limits, so the smaller one applies: raising the extractor
limit above `defaults.body_limit_bytes` also needs `.max_request_body(bytes)`.
A handler can read the raw body as a stream to avoid buffering large uploads.

An upload handler that waits for the full body before responding must also
finish within the request deadline (30 seconds by default). For longer uploads,
set `.request_timeout(duration)` or `.no_request_timeout()` on that operation,
subject to `defaults.max_request_timeout`.

Out-of-process gears use their own ingress limits. The gateway's reverse-proxy
fallback uses the gateway default and buffers at most 100 MiB per request.

### Internal listener (Flight Control)

In Flight Control the gateway can serve the routes other processes call on a
second listener, so that listener can require client certificates while the
edge listener (`bind_addr`) keeps serving external clients and the kubelet
probes ([ADR-0013](../../../docs/arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md),
"Flight Control internal listener").

```yaml
gears:
  api-gateway:
    config:
      bind_addr: "0.0.0.0:8080"              # edge listener, unchanged
      internal_bind_addr: "0.0.0.0:8443"     # internal listener
      internal_advertise_uri: "https://flight-control-internal.gears.svc.cluster.local:8443"
      internal_tls:                          # same shape as oop_http.tls
        bundle: internal                     # a name from tls.bundles
        client_auth: required                # none | optional | required
      internal_routes_on_edge: true          # default; the secure profile overrides it to false
      # internal_allow_loopback_advertise: true  # single host only, see below
```

- **Internal routes** are the operations that are not exposed
  (`OperationSpec::is_internal`: no `.exposed()`, and every
  `.platform_authenticated()` route), such as the types-registry routes and
  the REST projection of a co-hosted authz-resolver. In Flight Control this
  includes `/service-discovery/v1/gears`, which the edge stops serving with
  `internal_routes_on_edge: false`. The internal listener serves only these:
  `/docs`, `/openapi.json`, the health probes, exposed routes and the reverse
  proxy answer 404 there. During start-up it answers a route that is not
  attached yet with the same retryable `503` starting response as the edge.
- **Known limit:** the directory advertises every REST gear of the process at
  the internal listener, exposed routes included. A process that resolves a
  gear with exposed contract methods through the directory gets 404 for them.
  The gateway logs a warning with these routes at start-up. A gear route
  registered without `OperationBuilder` is served on the edge only; the
  gateway logs a warning when the internal listener first refuses it.
- Both listeners serve one router with one middleware stack, so an internal
  route has the same tenant and platform auth layers on either listener; a
  client certificate is not a platform identity. A refused route gets the
  same answer as a path that matches no route (404, or `503` during
  start-up), with or without credentials, so the answer itself does not
  tell a refused route from an unknown path; it passes the access log and
  metrics. The edge `/openapi.json` and `/docs` leave out the internal
  operations, and the schemas only they use, when the edge does not serve
  them. On the edge this means that with `internal_routes_on_edge: false` an unknown path
  is a 404 before authentication. Known gap: with `gateway_proxy` enabled
  (as in the Flight Control chart), unknown paths on the edge still go
  through authentication to the proxy, so any caller can tell a refused route
  from an unknown path there: by status without credentials (404 against
  401), by the problem detail with them ("Not Found" against the proxy's "no
  upstream route registered").
- `trusted_proxy_hops` applies to the edge only: on the internal listener the
  client address (`ClientIp`, IP throttling keys) is the peer address, and
  forwarding headers are ignored.
- The edge keeps serving the internal routes by default, so workers with a
  static edge endpoint keep working during the rollout. With
  `internal_routes_on_edge: false` the edge answers 404 for them, before auth.
  `tls.secure_profile` has the same effect whatever the setting says, in every
  process that runs api-gateway: there, give each route for external clients
  `.exposed()` before enabling the profile. The gateway logs a warning at
  start-up with the routes the profile takes off the edge, and under
  `tls.between_processes: native` while the edge still serves internal routes.
- A raw route, which a gear registers without `OperationBuilder` (OAGW's
  `/oagw/v1/proxy/{*path}`), stays on the edge under `tls.secure_profile` too.
  Only the default policy makes it need a bearer, so the profile refuses
  `auth_disabled: true` and `require_auth_by_default: false` at start-up, in
  every mode, and the gateway logs a warning that names the paths no
  operation declares (a raw method on a declared path is not reported).
- The service directory advertises `internal_advertise_uri` for the gears the
  gateway hosts, in place of `advertise_uri`. Unset, it is derived from the
  bound address and `prefix_path`, `https` when `internal_tls` is set. An
  unspecified `internal_bind_addr` (`0.0.0.0`, `::`) without it is a start-up
  error.
- The advertised host must be reachable from other hosts. A loopback host
  (`127.0.0.0/8` in any spelling, such as `127.1`; `::1`; `localhost`),
  explicit or derived from a loopback
  `internal_bind_addr`, is a start-up error unless
  `internal_allow_loopback_advertise: true`, the counterpart of
  `oop_http.allow_loopback_advertise`: a process on another host would dial its
  own loopback. Set it only when every process runs on this host. An
  unspecified host is always refused.
- `internal_advertise_uri` follows the rules of `oop_http.advertise_uri`: it is
  an `http` or `https` URL without userinfo; an
  `http` URI with `internal_tls` is refused; under
  `tls.between_processes: native` the listener needs `internal_tls` unless it
  is bound to loopback, a non-loopback advertised URI must be `https`, and a
  non-loopback bind needs an explicit URI whose host a certificate SAN names.
  Under `native`, every process that runs api-gateway needs
  `internal_bind_addr`.
- `internal_advertise_uri`, `internal_tls`,
  `internal_allow_loopback_advertise: true` and
  `internal_routes_on_edge: false` without `internal_bind_addr` are start-up
  errors.
- A reloaded leaf that no longer names the host of `internal_advertise_uri` is
  logged as a warning on the first handshake after the reload, and is served
  all the same.
- TLS handshake failures are audited and counted with
  `listener = "api_gateway_internal"`.

### Request timeout

`defaults.request_timeout` is the deadline for a handler to produce a response,
written as a humantime duration (`"30s"`, `"2m"`, `"1500ms"`). It defaults to
`30s`. A request still running at the deadline is answered with a canonical
`deadline_exceeded` problem (HTTP 504). Zero is rejected at startup. An
optional `defaults.max_request_timeout` caps longer per-route deadlines and
explicit route timeout opt-outs; it must be at least `defaults.request_timeout`.
When unset, route declarations have no additional cap.

The deadline ends once the response headers are returned, so streamed bodies
(SSE, chunked downloads, proxied streams) and upgraded WebSocket connections
are not cut off by it.

### Per-route timeouts

An operation overrides the global deadline with `OperationBuilder`:

- `.request_timeout(duration)` — a route-specific deadline (e.g. a
  synchronous-publish route that legitimately holds the response longer).
- `.no_request_timeout()` — no server-side deadline when the gateway has no
  maximum cap; for long-lived
  streaming routes (SSE, multipart streams) a unary timeout would truncate.
  When `defaults.max_request_timeout` is set, the cap also bounds the handler's
  time to produce response headers; after headers are returned, streamed bodies
  remain unbounded.

The declared value is emitted as the `x-toolkit-request-timeout` `OpenAPI`
extension (`"60s"`, or `"none"`), so an edge gateway reverse-proxying the
route honours the same deadline via its `ProxyRegistry` route table, subject to
the edge gateway's configured `defaults.max_request_timeout`.

## License

Licensed under Apache-2.0.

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

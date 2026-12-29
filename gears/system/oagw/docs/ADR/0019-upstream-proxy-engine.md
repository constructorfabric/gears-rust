---
description: "OAGW forwards upstream traffic through the in-house toolkit-http-proxy engine instead of Pingora's in-memory duplex bridge."
status: proposed
date: 2026-10-25
---

# Upstream Proxy Engine — toolkit-http-proxy Instead of the Pingora Bridge

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Forwarding](#forwarding)
  - [Endpoint Selection](#endpoint-selection)
  - [Error Mapping](#error-mapping)
  - [WebSocket](#websocket)
  - [OAuth2 Token Cache](#oauth2-token-cache)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [toolkit-http-proxy engine](#toolkit-http-proxy-engine)
  - [Keep the Pingora bridge](#keep-the-pingora-bridge)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-oagw-adr-upstream-proxy-engine`

## Context and Problem Statement

The data plane forwarded each request into Pingora over an in-memory `tokio::io::duplex` pipe: the request was serialized to HTTP/1.1 text with routing context in `x-oagw-internal-*` headers, Pingora's `ProxyHttp` hooks picked the peer, filtered headers and mapped errors, and OAGW parsed the HTTP/1.1 response back from the pipe. Pingora blocks the FIPS dependency policy and pins tokio, and the bridge costs two serializations and a spawned task per request while dropping trailers. The platform decided to replace Pingora with a shared engine ([toolkit ADR-0004](../../../../../docs/adrs/toolkit/0004-toolkit-http-proxy-engine.md)). This ADR records how OAGW uses it.

## Decision Drivers

* Keep OAGW's externally visible behaviour: status codes, error types, `X-OAGW-Error-Source`, retry semantics (no retries by OAGW, scenario 12.6; the engine resends in fewer cases than Pingora did), SSE and WebSocket behaviour, SSRF policy.
* Keep the gear's pipeline (auth, guards, transforms, rate limits) in OAGW; the engine only moves bytes.
* Remove every Pingora type and the bridge from the gear.

## Considered Options

* Forward through the `toolkit-http-proxy` engine
* Keep the Pingora bridge

## Decision Outcome

Chosen option: "Forward through the `toolkit-http-proxy` engine".

### Forwarding

`infra/proxy/engine.rs` builds one `ProxyClient` per gear (connect timeout 10 s, read timeout `proxy_timeout_secs`, idle connections 90 s, 128 idle connections per host, ALPN cache TTL `protocol_cache_ttl_secs`). `DataPlaneServiceImpl::forward` hands the request to it directly: buffered bodies go out with `Content-Length`, an empty body with `Content-Length: 0` for methods that give a body a meaning (and without framing headers for `GET` and the like), streaming bodies chunk by chunk with `max_body_size` enforced on the fly (413 `PAYLOAD_TOO_LARGE` on breach, 400 `BODY_READ_FAILED` when the client's stream fails, 400 `INVALID_CONTENT_LENGTH` when it yields more or fewer bytes than its `Content-Length`; the upstream request is aborted without completing its framing, and if the upstream's response head already arrived, that response is relayed instead). `request_timeout` bounds target resolution and the time to the response head together. As with the Pingora bridge, a streamed body that fails or breaches the limit after the upstream already answered cannot change that answer: the upload is aborted and the response is relayed (or fails mid-stream if the upstream stops). The response body streams back to the response pipeline; SSE responses keep the idle/shutdown lifecycle wrapper. Upstream responses lose every `x-oagw-*` header before the pipeline sees them, so an upstream can never claim `X-OAGW-Error-Source: gateway`.

`https`, `wss` and `wt` endpoints use TLS; `wss` is HTTP/1.1 only; `http` and `grpc` are cleartext HTTP/1.1.

The internal context headers (`x-oagw-internal-*`) are gone; inbound `x-oagw-*` headers are still stripped.

Two engine capabilities are not used by OAGW yet:
- **Response trailers.** The engine forwards them sanitized, but OAGW turns the response body into a data stream, which drops them, and its own header sanitizing removes `Trailer`. Forwarding them (gRPC) needs a body type that carries trailers through the response pipeline.
- **Header case.** On HTTP/1.1 the engine sends a request with the header case recorded in hyper's case map. With its `preserve_header_case` option on, it also records the case of response headers; the option is off by default because it costs about 8% CPU on small responses. To use this, OAGW would have to enable `preserve_header_case` on its own HTTP/1.1 server, keep the request and response extensions through the pipeline, and, for response case, turn on the engine option.

### Endpoint Selection

`PoolEndpointSelector` replaces `PingoraEndpointSelector` with the same contract ([ADR-0018](./0018-optional-persistence.md), "Endpoint Pool Freshness Across Replicas"): one `BackendPool` per multi-endpoint upstream, rebuilt when the endpoint list changes, dropped after 10 minutes unused (swept every minute), DNS refreshed every 30 s, TCP health checks every 10 s (the first one immediately), round-robin over healthy members, every resolved address checked by the SSRF policy. Single-endpoint and `X-OAGW-Target-Host` selection resolve DNS on the request path with retries (100/500/2500 ms) and connect to the first address the SSRF policy allows.

### Error Mapping

| Engine error kind | `DomainError` |
|---|---|
| `ConnectTimeout` | `ConnectionTimeout` |
| `ReadTimeout`, `WriteTimeout` | `RequestTimeout` |
| `Http2` | `ProtocolError` (the engine also evicts the host's ALPN hint) |
| `Read`, `Write` | `StreamAborted` |
| `ConnectNoRoute`, `Connect` | `LinkUnavailable` |
| `ConnectRefused`, `ConnectionClosed`, `TlsHandshake`, `TlsHandshakeTimeout`, `InvalidCertificate`, `Protocol` | `DownstreamError` |
| `InvalidRequest` | `Validation` |
| `Configuration` | `Internal` |

This is the former `fail_to_proxy` table. Engine failures now return through the normal `DomainError` path (so transform `on_error` plugins run for them, which they did not with Pingora-written responses); the REST layer writes the RFC 9457 body with `X-OAGW-Error-Source: gateway`.

A request is retried at most once, by the engine (see [toolkit ADR-0004](../../../../../docs/adrs/toolkit/0004-toolkit-http-proxy-engine.md), "Retry"): when it never left a stale pooled connection; when the upstream refused the HTTP/2 stream or asked for HTTP/1.1; and, for idempotent methods only, after a graceful `GOAWAY` or a keep-alive race on HTTP/1.1. This narrows what OAGW did with Pingora: it retried up to 16 times (Pingora's default `max_retries`), any method after a graceful `GOAWAY`, `REFUSED_STREAM` or `HTTP_1_1_REQUIRED`, and idempotent methods on a reused connection that failed. A `POST` that fails with a closed connection or an upstream error is never resent, so scenario 12.6 holds. OAGW attaches every buffered request body as a `ReplayableBody`, so these requests can be resent. A streamed body is wrapped in the engine's `replay_tee` (amended by [#4981](https://github.com/constructorfabric/gears-rust/issues/4981)): its first `request_retry_buffer_bytes` (default 1 MiB) are copied as they are sent, and a resend sends the copy followed by the rest of the stream; a longer body is not resent.

Engine failures are now returned as `Err(DomainError)`. With Pingora they came back as a gateway-written `502`/`504` response, so this changes what callers see:
- in-process SDK callers (mini-chat, construct) get an error instead of an `Ok` response with a problem body;
- gateway-originated errors no longer pass the response guards, transforms, CORS, header rules and rate-limit headers that ran on that synthetic response; `on_error` transforms run instead;
- metrics count them as errors rather than as successful exchanges with status `502`.

### WebSocket

`ProxyClient::upgrade` opens a dedicated HTTP/1.1 connection, validates the handshake (`GET`, `Upgrade: websocket`, no body) and hands out hyper's upgraded stream only after a `101` with `Upgrade: websocket` (`UpgradeOutcome::Switched`). Any other answer comes back as `UpgradeOutcome::Rejected` with the upstream's response.

Amended by [#6126](https://github.com/constructorfabric/gears-rust/issues/6126) (in-process WebSocket sessions for OpenAI Realtime, Azure OpenAI and Gemini Live):

* **Refusals are the upstream's answer.** A rejected upgrade is no longer a gateway `ProtocolError`. OAGW returns the upstream's status and headers (after the response guards, header rules and sanitization) and at most `websocket_rejection_body_limit_bytes` of its body (default 64 KiB, read under the request deadline), with `Content-Length` set and the source `upstream` (`ErrorSource::Upstream` in the SDK, `X-OAGW-Error-Source: upstream` over REST). A cut body is marked by the `BodyTruncated` extension in the SDK and `X-OAGW-Body-Truncated: true` over REST. Refusals that OAGW makes itself (authorization, rate limit, open circuit, upgrade timeout, connection errors) stay canonical errors with the source `gateway`. For HTTP 204 and 304, OAGW returns an empty body without `Content-Length` or a truncation marker.
* **The session starts at the `101`.** `websocket::start_relay` starts the session as soon as the `101` passes the pipeline, whether or not the caller ever takes it: the session gauge and duration histogram count from there, the idle timeout runs from there, and a gateway stop ends it. The response extensions hold a `WebSocketTunnelSlot` that is taken once. Until then the upstream is not read (TCP holds its bytes); an idle timeout or stop before the take sends a masked Close `1001` to the upstream at once, and a caller attached within `websocket_close_timeout_secs` after it still gets its own Close `1001` (a REST client is attached only once its `101` is written); after that the session holds nothing. Dropping the response untaken closes the upstream at once.
* **Two ways to take it.** In-process callers take a `WebSocketTunnel`: the slot puts a `64 KiB` in-memory pipe per direction between the relay and the tunnel. `WebSocketTunnel::from_response` (raw bytes) and `WebSocketStream::from_response` (framed messages) do not check `Sec-WebSocket-Accept`, having no key; `WebSocketHandshake::into_tunnel` / `into_stream` do, through `WebSocketHandshake::verify` (status `101`, exactly one matching `Sec-WebSocket-Accept`, at most one offered subprotocol, no extension). The REST handler attaches the client's upgraded connection to the slot instead (`take_attacher`), so the REST data path stays direct: one relay between the client and the upstream, no pipe and no second copy loop.
* **Bounded relay.** The relay copies with cancellation-safe pumps instead of `copy_bidirectional`. A direction whose write stays blocked for `websocket_idle_timeout_secs` ends the session even while the other direction has traffic. On idle timeout or gateway stop, OAGW sends Close `1001` to both sides at a frame boundary, best effort and bounded by `websocket_close_timeout_secs`, and records the reason (`IdleTimeout` or `GatewayStopping`) on the tunnel so the SDK reports it even when the Close could not be delivered.
* **Bounded drop.** A dropped `WebSocketTunnel` signals its relay directly (`TunnelOwner`), not through the pipe: a pump blocked writing to an upstream that stopped reading never reads the pipe again, so it would not see the end. From that signal, or from a failed write toward the caller, the relay keeps forwarding what the caller already wrote (a Close, for example) and ends the session at the latest `websocket_close_timeout_secs` later; an idle timeout or gateway stop in that time does not extend it. A REST client is noticed through its connection; with a blocked upstream that is bounded by the idle timeout.
* **SDK codec.** The framed stream uses `tokio-tungstenite` in the client role (no TLS, no compression). Defaults: 1 MiB per frame, 4 MiB per message (`WebSocketConfig`). A larger incoming frame or message fails with `StreamingError::WebSocketTooLarge` and sends Close `1009` within the close timeout. An outgoing message over `max_message_size` is refused by `send` with the same error before anything is written; the codec's write buffer is bounded at `64 KiB` plus one message, and a send of a legal message waits for the upstream instead of buffering more. Send errors keep their type (`IdleTimeout`, `ClosedByGateway`). A negotiated extension is refused with `WebSocketUpgradeError::UnsupportedExtension`.

### OAuth2 Token Cache

`pingora-memory-cache` is replaced by `infra/ttl_cache.rs`: a bounded, sharded LRU (`lru` crate) with per-entry TTL. Semantics kept from [ADR-0016](./0016-oauth2-client-credentials-auth-plugin.md): capacity-bounded, per-entry TTL, a zero TTL is not cached, entries are dropped (and zeroized) on eviction. TinyUFO admission is not reproduced; with capacity well above the number of distinct client credentials, LRU behaves the same.

### Consequences

* OAGW depends on `toolkit-http-proxy` and `lru`; the `fips` feature forwards to `toolkit-http-proxy/fips`, `test-utils` to `toolkit-http-proxy/test-utils`.
* `session_bridge.rs` and `pingora_proxy.rs` are removed; `streaming.rs`, `engine.rs` and `endpoint_selector.rs` replace them.
* Feature 0004's bridge algorithm and Pingora DoD are replaced by its [Upstream Forwarding](../features/0004-cpt-cf-oagw-feature-proxy-engine.md#upstream-forwarding) algorithm and [Implement Upstream Proxy Engine](../features/0004-cpt-cf-oagw-feature-proxy-engine.md#implement-upstream-proxy-engine) DoD.

### Confirmation

* `cargo nextest run -p cf-gears-oagw`: the existing unit and integration suites (`proxy_integration`, `e2e_http2_test`, `e2e_smoke_test`, WebSocket) pass without changes to their assertions.
* `make e2e-local SUITE=oagw` and `make e2e-oagw-sqlite`.
* `cargo bench -p cf-gears-oagw --bench proxy_roundtrip` against the Pingora baseline.

## Pros and Cons of the Options

### toolkit-http-proxy engine

* Good, because FIPS-hardened TLS, no tokio pin, no per-request bridge.
* Good, because errors are typed end to end instead of round-tripping through a problem body on the pipe.
* Bad, because the gear depends on an in-house engine (owned and tested in `libs/`).

### Keep the Pingora bridge

* Good, because no migration.
* Bad, because every driver of toolkit ADR-0004 remains unaddressed.

## More Information

Benchmarks and the security regression matrix: [toolkit ADR-0004](../../../../../docs/adrs/toolkit/0004-toolkit-http-proxy-engine.md).

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-oagw-nfr-low-latency` — removes the per-request serialization bridge and adds HTTP/2 multiplexing.
* Feature 0004, [Implement Upstream Proxy Engine](../features/0004-cpt-cf-oagw-feature-proxy-engine.md#implement-upstream-proxy-engine) — defines the engine contract the proxy feature implements.
* `cpt-cf-oagw-adr-optional-persistence` — keeps its endpoint-pool freshness rule on the new selector.
* `cpt-cf-oagw-adr-oauth2-client-credentials-auth-plugin` — replaces the token cache implementation, keeping its semantics.

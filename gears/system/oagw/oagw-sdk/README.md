# OAGW SDK

SDK crate for the Outbound API Gateway gear, providing API traits, domain models, error types, and streaming utilities.

## Overview

This crate defines the transport-agnostic interface for the OAGW gear:

- **`ServiceGatewayClientV1`** — Async trait for upstream/route management and request proxying
- **`Upstream` / `Route`** — Core domain models with builder-based construction
- **`ServiceGatewayError`** — Error types for all gateway operations; `request_not_sent()` tells whether a retry is safe for any method
- **`reason`** — Wire `reason` codes with typed enums: `auth`, `permission`, `unavailable` (why a 502/503: `REQUEST_NOT_SENT`, `REQUEST_MAY_HAVE_BEEN_SENT`, `UPSTREAM_DISABLED`, `CREDENTIAL_STORE_UNAVAILABLE`, `IDENTITY_PROVIDER_UNAVAILABLE`) and `timeout` (504)
- **`Body`** — Request/response body abstraction (`Bytes` / `Stream` / `Empty`)
- **`ServerEventsStream`** — SSE response parser with typed event support
- **`WebSocketStream`** — WebSocket abstraction with sender/receiver halves; with `WebSocketHandshake` and `WebSocketTunnel` it opens sessions through `proxy_request`
- **`Json<T>`** — Codec for typed SSE events and WebSocket messages

## Usage

### Getting the Client

```rust
use oagw_sdk::api::ServiceGatewayClientV1;

let gw = hub.get::<dyn ServiceGatewayClientV1>()?;
```

### Proxying an HTTP request

```rust
let req = http::Request::builder()
    .method("POST")
    .uri("/openai/v1/chat/completions")
    .body(Body::from(r#"{"model":"gpt-4"}"#))?;

let resp = gw.proxy_request(ctx, req).await?;
let bytes = resp.into_body().into_bytes().await?;
```

### Sending only while the configuration is the one you checked

`resolve_proxy_target` returns the configuration a call would use, with its
`revision`. Put that revision into the request as `ExpectedRevision`, and the
call runs only while the configuration is still the same; otherwise it fails
before a credential is read, a rate limit is charged or anything is sent.
This example is compiled as `expected_revision_example` in `tests/usage.rs`:

```rust
use oagw_sdk::api::ServiceGatewayClientV1;
use oagw_sdk::{Body, ExpectedRevision, precondition};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

/// `Ok(None)`: the configuration changed in between, so check it again.
async fn send_if_unchanged(
    gw: &dyn ServiceGatewayClientV1,
    ctx: SecurityContext,
) -> Result<Option<http::Response<Body>>, Box<dyn std::error::Error>> {
    let target = gw
        .resolve_proxy_target(ctx.clone(), "openai", "POST", "/v1/chat/completions")
        .await?;
    if target.upstream.auth.is_none() {
        return Err("the upstream sends no credential".into());
    }

    let mut req = http::Request::post("/openai/v1/chat/completions").body(Body::Empty)?;
    req.extensions_mut()
        .insert(ExpectedRevision(target.revision));
    match gw.proxy_request(ctx, req).await {
        Ok(resp) => Ok(Some(resp)),
        Err(CanonicalError::FailedPrecondition { ctx, .. })
            if ctx
                .violations
                .iter()
                .any(|v| v.type_ == precondition::VERSION) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}
```

With several gateway replicas, one that has not seen a recent change yet
answers from the configuration before it (for at most `proxy_cache.ttl`, 1
minute by default, while its database is reachable). It may refuse a revision
you have just resolved: try again after a short delay, a bounded number of
times.

A revision you store does not come back for another configuration, with two
exceptions:

- During an upgrade from a gateway version without configuration revisions,
  replicas of that version may change the configuration without changing its
  revision. Rely on `ExpectedRevision`, and on revisions you resolved, only
  from the moment every replica runs the new version.
- After the gateway database is restored from a backup, later writes can repeat
  a revision resolved between the backup and the restore. Drop the revisions
  you stored and resolve again.

The extension works in process. A client of your own that sends requests over
a network has to refuse a request with an `ExpectedRevision` it cannot carry,
not drop it.

### Streaming a request body

A `Body::Stream` is sent as it is read. Set `Content-Length` when the length
is known: the upstream gets it instead of chunked framing (many upstreams and
signed requests need it), and a stream of another length fails the request
with 400 `INVALID_CONTENT_LENGTH`. End the stream right after its last byte
(drop a channel's sender, for example): without a `Content-Length` the
request waits for the end, and with one, data yielded after the declared
length is not seen.

```rust
let req = http::Request::builder()
    .method("PUT")
    .uri("/storage/v1/objects/report.bin")
    .header(http::header::CONTENT_LENGTH, len)
    .body(Body::Stream(stream))?;
```

### Consuming an SSE stream

```rust
let req = http::Request::get("/openai/v1/chat/completions").body(Body::Empty)?;
let resp = gw.proxy_request(ctx, req).await?;

match ServerEventsStream::from_response::<ServerEvent>(resp) {
    ServerEventsResponse::Events(mut stream) => {
        while let Some(event) = stream.next().await {
            println!("{}", event?.data);
        }
    }
    ServerEventsResponse::Response(resp) => { /* non-SSE fallback */ }
}
```

One event may take up to 16 MiB (`sse::DEFAULT_MAX_EVENT_BYTES`, its lines with
their line endings). A larger event, or a body that never ends an event with a
blank line, ends the stream with `StreamingError::EventTooLarge`; set another
limit with `ServerEventsStream::from_response_with_max_event_bytes`.

An event the body ends before its blank line is dropped, at a clean end too
(W3C EventSource). A body error ends the stream with that error; invalid UTF-8
ends it with `StreamingError::ServerEventsParse`.

### Opening a WebSocket session (OpenAI Realtime, Azure OpenAI, Gemini Live)

`proxy_request` runs a WebSocket handshake through the same pipeline as any
request (authorization, upstream auth plugin such as `api-key`,
`x-goog-api-key` or an OAuth2 bearer, rate limits, circuit breaker, header
rules). `WebSocketHandshake` builds the request and checks the `101`
(status, a single matching `Sec-WebSocket-Accept`, an offered subprotocol,
no extension). This example is compiled as `realtime_session_example` in
`tests/usage.rs`:

```rust
use oagw_sdk::api::ServiceGatewayClientV1;
use oagw_sdk::ws::{WebSocketHandshake, WebSocketMessage, WebSocketUpgradeError};
use toolkit_security::SecurityContext;

/// The first server event, or the upstream's refusal status.
async fn realtime_session(
    gw: &dyn ServiceGatewayClientV1,
    ctx: SecurityContext,
) -> Result<Result<Option<String>, http::StatusCode>, Box<dyn std::error::Error>> {
    let (mut req, handshake) = WebSocketHandshake::request(
        "/openai/v1/realtime?model=gpt-realtime".parse()?,
        &[], // offered subprotocols
    )?;
    // Forwarded only with a passthrough rule for it on the upstream.
    req.headers_mut()
        .insert("openai-beta", http::HeaderValue::from_static("realtime=v1"));

    let resp = gw.proxy_request(ctx, req).await?;
    let ws = match handshake.into_stream(resp) {
        Ok(ws) => ws,
        // The upstream refused: its own status, headers and body (at most
        // 64 KiB by default; `BodyTruncated` in the extensions when cut).
        Err(WebSocketUpgradeError::NotSwitchingProtocols { response }) => {
            return Ok(Err(response.status()));
        }
        Err(e) => return Err(e.into()),
    };

    let (mut tx, mut rx) = ws.split(); // the halves may live in different tasks
    tx.send(&WebSocketMessage::Text(r#"{"type":"session.update"}"#.into()))
        .await?;
    while let Some(msg) = rx.recv_message().await {
        if let WebSocketMessage::Text(event) = msg? {
            // Done while the session is open: start the close handshake.
            tx.send(&WebSocketMessage::Close(None)).await?;
            return Ok(Ok(Some(event)));
        }
        // Binary, Ping and Pong are skipped here. So is the upstream's
        // Close (its code and reason are in the frame): the codec answers it
        // on the next read, so do not send another one, and the loop ends
        // once the upstream closes the connection.
    }
    Ok(Ok(None))
}
```

- `recv_message()` returns every message, control messages included;
  `recv_data()` returns only Text and Binary payloads (`recv()` is deprecated).
- An incoming frame over 1 MiB or message over 4 MiB fails with
  `StreamingError::WebSocketTooLarge` and the upstream gets Close 1009 (best
  effort, within `WebSocketConfig::close_timeout`, 5 s by default). An
  outgoing message over 4 MiB is refused by `send` with the same error and
  nothing is written; a legal one waits while the upstream reads slowly.
  Change the limits with `into_stream_with_config` and `WebSocketConfig`.
  Outgoing Ping, Pong, and Close payloads must fit the 125-byte control-frame
  limit. A Close status code uses two of those bytes.
- The SDK flushes the reply to a peer Close before reporting the message.
  If the reply is blocked for `WebSocketConfig::close_timeout`, the SDK
  closes the tunnel and still reports the peer's Close.
- When the gateway ends the session (idle timeout, gateway stop) it sends
  Close 1001, best effort within its `websocket_close_timeout_secs` (5 s by
  default). The next read, and any send, returns
  `StreamingError::IdleTimeout` or `StreamingError::ClosedByGateway`, also
  when that Close never arrived.
- Compression extensions are not supported (`UnsupportedExtension`).
- Dropping the response untaken ends the session at once. Dropping the
  stream (or both halves) or the tunnel lets what was already written reach
  the upstream, then closes the upstream connection, at the latest
  `websocket_close_timeout_secs` after the drop, even when the upstream
  stopped reading.
- The session is taken once: `WebSocketTunnel::from_response` gives the raw
  bytes instead, for a codec of your own. `WebSocketTunnel::from_response`
  and `WebSocketStream::from_response` do not check `Sec-WebSocket-Accept`
  (they have no key); `WebSocketHandshake::into_stream` and `into_tunnel` do.

## Features

- `axum` — enables `ws::axum_adapter` for bridging axum WebSocket upgrades into `WebSocketStream`

## License

Apache-2.0

// Updated: 2026-04-07 by Constructor Tech
use bytes::Bytes;

use crate::domain::error::{Dispatch, DomainError};
use crate::infra::proxy::headers;
use crate::infra::proxy::upload_drain::{ClientUpload, UploadDrain};
use axum::body::Body;
use axum::extract::{Extension, Request};
use axum::response::Response;
use futures_util::StreamExt as _;
use http::StatusCode;
use oagw_sdk::api::{BodyTruncated, ErrorSource};
use oagw_sdk::field;
use oagw_sdk::ws::WebSocketTunnelSlot;
use toolkit_canonical_errors::ForeignPassthrough;
use toolkit_security::SecurityContext;
use tracing::Instrument;

use crate::api::rest::error::error_response;
use crate::gear::AppState;

/// Proxy handler for `/oagw/v1/proxy/{alias}/{path:.*}`.
///
/// Parses the alias and path suffix from the URL, validates the request,
/// builds an `http::Request<oagw_sdk::Body>`, and delegates to the Data Plane service.
///
/// The request body is streamed to the Data Plane, which forwards it as it
/// arrives (or reads it whole when a stage needs its bytes, such as a
/// payload-hashing signer).
///
/// For WebSocket upgrade requests (`Upgrade: websocket`), extracts the
/// `hyper::upgrade::OnUpgrade` handle, ignores the body, and spawns a
/// bidirectional byte-forwarding task after receiving a 101 response.
pub async fn proxy_handler(
    Extension(state): Extension<AppState>,
    Extension(ctx): Extension<SecurityContext>,
    req: Request,
) -> Response {
    proxy(state, ctx, req).await.unwrap_or_else(error_response)
}

/// The body of [`proxy_handler`]. A failure stays a [`DomainError`] until the
/// handler renders it, so this `Result` does not carry a 128-byte `Response`.
async fn proxy(
    state: AppState,
    ctx: SecurityContext,
    req: Request,
) -> Result<Response, DomainError> {
    // A CORS preflight (OPTIONS with `Origin` and
    // `Access-Control-Request-Method`) gets a permissive 204 without upstream
    // resolution; the actual request validates the origin against the
    // upstream's CORS config. It cannot be routed: the API gateway does not
    // authenticate a preflight, so there is no tenant to resolve the alias
    // for. Every other OPTIONS is routed like any other method.
    if req.method() == http::Method::OPTIONS
        && req.headers().contains_key(http::header::ORIGIN)
        && req
            .headers()
            .contains_key(http::header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        let origin = req
            .headers()
            .get(http::header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("*");

        let requested_method = req
            .headers()
            .get(http::header::ACCESS_CONTROL_REQUEST_METHOD)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        let requested_headers = req
            .headers()
            .get(http::header::ACCESS_CONTROL_REQUEST_HEADERS)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        return Ok(Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("access-control-allow-origin", origin)
            .header("access-control-allow-methods", requested_method)
            .header("access-control-allow-headers", requested_headers)
            .header("access-control-allow-credentials", "true")
            .header("access-control-max-age", "86400")
            .header(
                "vary",
                "Origin, Access-Control-Request-Method, Access-Control-Request-Headers",
            )
            .body(Body::empty())
            .unwrap());
    }

    let max_body_size = state.config.max_body_size_bytes;
    let (parts, body) = req.into_parts();

    // Authorize before anything reads, buffers or validates the request
    // (WebSocket, path, body): a caller without `proxy:invoke` gets 403, not
    // a 400 from a request check (#4981).
    //
    // The body is read by the Data Plane; a client gone mid-upload is
    // counted there as `Cancelled`.
    let grant = state.dp.authorize_proxy(ctx, &parts.method).await?;
    let GrantedRequest {
        proxy_req,
        on_upgrade,
        upload_drain,
    } = match granted_request(parts, body, max_body_size) {
        Ok(prepared) => prepared,
        Err(err) => {
            state.dp.reject_granted(grant, &err);
            return Err(err);
        }
    };

    // Execute proxy pipeline.
    let proxy_resp = state.dp.proxy_request_granted(grant, proxy_req).await?;

    // Convert http::Response<oagw_sdk::Body> to axum Response.
    let (mut resp_parts, sdk_body) = proxy_resp.into_parts();

    // Handle WebSocket 101 Switching Protocols.
    if resp_parts.status == StatusCode::SWITCHING_PROTOCOLS {
        // The session already runs (counted, idle timeout, gateway stop);
        // the client's upgraded connection is attached to it directly, so the
        // relay copies between the client and the upstream with no buffer in
        // between.
        let attacher = resp_parts
            .extensions
            .remove::<WebSocketTunnelSlot>()
            .and_then(|slot| slot.take_attacher())
            .ok_or_else(|| DomainError::Internal {
                message: "101 Switching Protocols but the WebSocket session is missing".into(),
            })?;
        let on_upgrade = on_upgrade.ok_or_else(|| DomainError::ProtocolError {
            detail: "WebSocket upgrade requested but connection does not support upgrades".into(),
            instance: String::new(),
            dispatch: Dispatch::MaybeSent,
        })?;

        // Build the 101 response to return to hyper (triggers the upgrade).
        let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
        for (name, value) in &resp_parts.headers {
            builder = builder.header(name, value);
        }
        // Data now originates from upstream — consistent with the non-upgrade path.
        builder = builder.header("x-oagw-error-source", ErrorSource::Upstream.as_str());
        let response = builder
            .body(Body::empty())
            .map_err(|e| DomainError::Internal {
                message: format!("failed to build WebSocket upgrade response: {e}"),
            })?;

        // Await the upgrade (it completes after hyper sends the 101 to the
        // client) and hand the connection to the session. A failed upgrade
        // drops the attacher, which ends the session.
        let span = tracing::Span::current();
        tokio::spawn(
            async move {
                match on_upgrade.await {
                    Ok(upgraded) => attacher.attach(hyper_util::rt::TokioIo::new(upgraded)),
                    Err(e) => {
                        tracing::warn!(error = %e, "WebSocket upgrade failed");
                    }
                }
            }
            .instrument(span),
        );

        return Ok(response);
    }

    let error_source = resp_parts
        .extensions
        .get::<ErrorSource>()
        .copied()
        .unwrap_or(ErrorSource::Gateway);

    // Build axum response.
    // Response headers are already sanitized by the DP service layer.
    let mut builder = Response::builder().status(resp_parts.status);

    for (name, value) in &resp_parts.headers {
        builder = builder.header(name, value);
    }

    // Add error source header.
    builder = builder.header("x-oagw-error-source", error_source.as_str());
    // A body the gateway cut at a limit (an upstream's refusal of a
    // WebSocket upgrade) says so.
    if resp_parts.extensions.get::<BodyTruncated>().is_some() {
        builder = builder.header(oagw_sdk::BODY_TRUNCATED_HEADER, "true");
    }

    // The upstream may have answered before the client sent its whole body.
    // Keep reading that body, or the client's connection closes under its
    // upload and it may never see this answer. Only for the upstream's own
    // answer: a request the gateway refused (a rate limit, a body too large)
    // gets no further reading.
    let answer = match upload_drain {
        Some(drain) if error_source == ErrorSource::Upstream => {
            drain.after_answer(max_body_size, state.stream_shutdown.subscribe())
        }
        _ => None,
    };

    // Stream the response body, which holds `answer` until it ends.
    let body = Body::from_stream(
        yield_before_error(sdk_body.into_stream()).inspect(move |_| {
            let _held = &answer;
        }),
    );

    let mut response = builder
        .body(body)
        .map_err(|e| DomainError::DownstreamError {
            detail: format!("failed to build response: {e}"),
            instance: String::new(),
            dispatch: Dispatch::MaybeSent,
        })?;

    // This is the Data Plane's own response (relayed from the real
    // upstream) - never constructed via
    // `CanonicalError`, regardless of `error_source`. `canonical_error_middleware`
    // (layered on this gear's routes) must not rewrite or even read it: doing
    // so would destroy the real error identity (including the
    // `x-oagw-error-source` header just set above) and force full buffering
    // of what is still a streamed body.
    response.extensions_mut().insert(ForeignPassthrough);
    Ok(response)
}

/// A validated request and what the handler keeps of it.
struct GrantedRequest {
    /// The request for the Data Plane, with the body as a stream.
    proxy_req: http::Request<oagw_sdk::Body>,
    /// The upgrade handle of a WebSocket upgrade.
    on_upgrade: Option<hyper::upgrade::OnUpgrade>,
    /// Reads the rest of a streamed HTTP/1.1 body after an early answer.
    upload_drain: Option<UploadDrain>,
}

/// Validate a granted request and prepare it for the Data Plane.
fn granted_request(
    mut parts: http::request::Parts,
    body: Body,
    max_body_size: usize,
) -> Result<GrantedRequest, DomainError> {
    // Detect WebSocket upgrade and extract the hyper upgrade handle.
    // This must happen before body consumption — the OnUpgrade future is
    // stored in extensions by hyper and is needed after returning the 101.
    let is_upgrade = headers::is_websocket_upgrade(&parts.headers);

    // RFC 6455 §4.1: WebSocket upgrade MUST be GET with no body.
    if is_upgrade {
        let path = parts.uri.path().to_string();
        if parts.method != http::Method::GET {
            return Err(DomainError::Validation {
                field: "method",
                reason: field::WS_UPGRADE_REQUIRES_GET,
                detail: "WebSocket upgrade requires GET method".into(),
                instance: path,
            });
        }
        if parts.headers.contains_key(http::header::CONTENT_LENGTH)
            || parts.headers.contains_key(http::header::TRANSFER_ENCODING)
        {
            return Err(DomainError::Validation {
                field: "body",
                reason: field::WS_UPGRADE_BODY_FORBIDDEN,
                detail: "WebSocket upgrade request must not contain a body".into(),
                instance: path,
            });
        }
    }

    let on_upgrade = if is_upgrade {
        parts.extensions.remove::<hyper::upgrade::OnUpgrade>()
    } else {
        None
    };

    // Parse alias from the URI to validate it's present.
    let path = parts.uri.path();
    let prefix = "/oagw/v1/proxy/";
    let remaining = path
        .strip_prefix(prefix)
        .ok_or_else(|| DomainError::Validation {
            field: "path",
            reason: field::INVALID_PROXY_PATH,
            detail: "invalid proxy path".into(),
            instance: path.to_string(),
        })?;

    // Validate alias is not empty.
    let alias_end = remaining.find('/').unwrap_or(remaining.len());
    if alias_end == 0 {
        return Err(DomainError::Validation {
            field: "path",
            reason: field::MISSING_ALIAS,
            detail: "missing alias in proxy path".into(),
            instance: path.to_string(),
        });
    }

    // Validate Content-Length if present (skip for WebSocket — no body).
    if !is_upgrade && let Some(cl) = parts.headers.get(http::header::CONTENT_LENGTH) {
        let cl_str = cl.to_str().map_err(|_| DomainError::Validation {
            field: "content-length",
            reason: field::INVALID_CONTENT_LENGTH,
            detail: "invalid Content-Length header".into(),
            instance: path.to_string(),
        })?;
        let cl_val: usize = cl_str.parse().map_err(|_| DomainError::Validation {
            field: "content-length",
            reason: field::INVALID_CONTENT_LENGTH,
            detail: format!("Content-Length is not a valid integer: '{cl_str}'"),
            instance: path.to_string(),
        })?;
        if cl_val > max_body_size {
            return Err(DomainError::PayloadTooLarge {
                detail: format!(
                    "request body of {cl_val} bytes exceeds maximum of {max_body_size} bytes"
                ),
                instance: path.to_string(),
            });
        }
    }

    // A WebSocket handshake has no body. A body hyper knows is empty (no
    // framing, `Content-Length: 0`) is not streamed. The rest is streamed
    // with the client's `Content-Length`, if any, as its length: hyper has
    // already checked its framing and ends the body there. `max_body_size`
    // is enforced while it streams.
    let (sdk_body, upload_drain) = if is_upgrade || axum::body::HttpBody::is_end_stream(&body) {
        (oagw_sdk::Body::Empty, None)
    } else {
        use futures_util::TryStreamExt as _;
        // A failed read here is this client's connection: one that closed
        // or reset is marked so the Data Plane counts it as `Cancelled`.
        let (upload, drain) =
            ClientUpload::new(body, parts.headers.contains_key(http::header::EXPECT));
        let stream =
            upload.map_err(|e| crate::infra::proxy::request_body::client_read_error(Box::new(e)));
        // HTTP/2 needs no drain: the server resets only the stream, after
        // the answer. An HTTP/1.0 client may need the close to see the
        // answer's end, so it is not delayed.
        let drain = (parts.version == http::Version::HTTP_11).then_some(drain);
        (oagw_sdk::Body::Stream(Box::pin(stream)), drain)
    };

    // Strip the proxy prefix from the URI so the DP receives /{alias}/{path}?query.
    let new_uri_str = if let Some(query) = parts.uri.query() {
        format!("/{remaining}?{query}")
    } else {
        format!("/{remaining}")
    };
    parts.uri = new_uri_str.parse().map_err(|_| DomainError::Validation {
        field: "path",
        reason: field::INVALID_REWRITTEN_URI,
        detail: "failed to parse proxy URI".into(),
        instance: path.to_string(),
    })?;

    Ok(GrantedRequest {
        proxy_req: http::Request::from_parts(parts, sdk_body),
        on_upgrade,
        upload_drain,
    })
}

/// Passes `body` on, yielding once before an error item.
///
/// hyper's HTTP/1 server drops what it has buffered (the head and the last
/// chunks) when the body fails in the same write pass. One `Pending` lets it
/// flush them first, so the caller keeps everything sent before the error.
/// This only helps when the socket takes the bytes at once; a full socket
/// buffer still loses them.
fn yield_before_error(
    body: oagw_sdk::body::BodyStream,
) -> impl futures_util::Stream<Item = Result<Bytes, oagw_sdk::body::BoxError>> + Send {
    use futures_util::StreamExt as _;
    body.then(|item| async move {
        if item.is_err() {
            tokio::task::yield_now().await;
        }
        item
    })
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod proxy_tests;

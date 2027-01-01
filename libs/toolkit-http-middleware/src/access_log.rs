//! Structured HTTP access log middleware.
//!
//! Emits one `tracing::info!` event per completed request with the
//! following fields:
//! `msg`, `pid`, `request_id`, `method`, `uri`, `remote_addr`,
//! `remote_addr_ip`, `remote_addr_port`, `client_ip`, `content_length`,
//! `user_agent`, `duration_ms`, `duration` (µs), `status`, `bytes_sent`.
//!
//! `remote_addr*` are the TCP peer: behind a reverse proxy, the proxy.
//! `client_ip` is the caller's address as the gateway resolved it (the
//! [`ClientIp`] extension: the peer, or with trusted proxy hops the
//! `X-Forwarded-For` entry the outermost trusted proxy wrote); empty when the
//! request carries no `ClientIp`. It is read before the request goes on, so a
//! request refused by auth or throttling is logged with it too.
//!
//! The event carries no `trace_id` field of its own: the JSON log-correlation
//! formatter splices the live `OTel` span's `trace_id` / `span_id` onto the top
//! level of every record, so a middleware-supplied copy would only duplicate
//! it. The body can finish outside the request span, so `CountingBody` restores
//! the context captured in the span before emitting the event.

use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::{body::Body, extract::ConnectInfo, middleware::Next, response::Response};
use bytes::Bytes;
use http_body::Frame;
use toolkit_security::ClientIp;

use super::request_id::XRequestId;

/// Middleware that emits a structured access log line for every HTTP request.
///
/// Must be placed **inside** the `TraceLayer` span (so the event inherits
/// trace context) and **outside** business middleware (auth, rate-limit, etc.)
/// so that the logged status reflects all middleware processing.
///
/// The log is emitted when the response body completes, errors or is dropped.
/// `bytes_sent` counts data bytes yielded by the body, even if the client
/// disconnects before receiving them.
pub async fn access_log_middleware(req: axum::extract::Request, next: Next) -> Response {
    let start = std::time::Instant::now();

    // --- Request-phase data capture ---

    let method = req.method().to_string();
    // Log the path plus a value-redacted query. The raw query would otherwise
    // land in the access log verbatim, so any secret a caller puts in a query
    // parameter (`?token=…`, `?api_key=…`) would be persisted in the clear.
    // Parameter *names* are kept for debuggability; only the values are redacted.
    let uri = match req.uri().query() {
        Some(query) => format!("{}?{}", req.uri().path(), redact_query(query)),
        None => req.uri().path().to_owned(),
    };

    let content_length: u64 = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    // Bounded: the header is caller-controlled and lands in every record.
    let user_agent = truncate_on_char_boundary(
        req.headers()
            .get(axum::http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        MAX_USER_AGENT_LEN,
    )
    .to_owned();

    let request_id = req
        .extensions()
        .get::<XRequestId>()
        .map_or_else(String::new, |x| x.0.clone());

    let (remote_addr, remote_addr_ip, remote_addr_port) = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| {
            let addr = ci.0;
            (addr.to_string(), addr.ip().to_string(), addr.port())
        })
        .unwrap_or_default();

    // Set by the gateway's client-address layer, which sits outside this one.
    let client_ip = req
        .extensions()
        .get::<ClientIp>()
        .map_or_else(String::new, |ip| ip.0.to_string());

    // --- Invoke downstream ---

    let response = next.run(req).await;

    // --- Response-phase data ---

    let status = response.status().as_u16();

    // Wrap the response body in a counting wrapper so that `bytes_sent`
    // reflects the actual number of bytes streamed to the client —
    // including chunked-transfer and SSE responses that have no
    // Content-Length header.
    let log_ctx = AccessLogContext {
        start,
        pid: std::process::id(),
        request_id,
        // Snapshot the active OTel context while still inside the `TraceLayer`
        // span, so `emit` can restore it on the drop path (see the field doc).
        otel_context: opentelemetry::Context::current(),
        method,
        uri,
        remote_addr,
        remote_addr_ip,
        remote_addr_port,
        client_ip,
        content_length,
        user_agent,
        status,
    };

    let (parts, body) = response.into_parts();
    let counting_body = CountingBody {
        inner: body,
        bytes_sent: 0,
        log_ctx: Some(log_ctx),
    };
    Response::from_parts(parts, Body::new(counting_body))
}

/// Redact query values, keeping parameter names: `user=matt&token=s3cret`
/// becomes `user=<redacted>&token=<redacted>`. A bare segment (no `=`) has no
/// name to keep, so the whole segment is redacted — a secret appended without a
/// key (`?s3cret`) must not leak. Redacting everything rather than allowlisting
/// keeps a newly added sensitive parameter safe by default.
fn redact_query(query: &str) -> String {
    query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) => format!("{key}=<redacted>"),
            None => "<redacted>".to_owned(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Longest `user_agent` written to the access log, in bytes.
const MAX_USER_AGENT_LEN: usize = 256;

/// The longest prefix of `value` that is at most `max` bytes and ends on a
/// `char` boundary.
fn truncate_on_char_boundary(value: &str, max: usize) -> &str {
    &value[..value.floor_char_boundary(max)]
}

/// All data needed to emit the access log once the body completes.
struct AccessLogContext {
    start: std::time::Instant,
    pid: u32,
    request_id: String,
    /// `OTel` context captured while the request was still inside the
    /// `TraceLayer` span, re-attached in `emit` so the log-correlation
    /// formatter can splice the live `trace_id` even on the drop path.
    otel_context: opentelemetry::Context,
    method: String,
    uri: String,
    remote_addr: String,
    remote_addr_ip: String,
    remote_addr_port: u16,
    client_ip: String,
    content_length: u64,
    user_agent: String,
    status: u16,
}

impl AccessLogContext {
    fn emit(self, bytes_sent: u64) {
        let elapsed = self.start.elapsed();
        let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let duration_micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);

        // Restore the captured context so the formatter resolves the span's
        // `trace_id` on the drop path; a no-op restore on the normal path.
        let _guard = self.otel_context.attach();

        tracing::info!(
            target: "access_log",
            msg = "response completed",
            pid = self.pid,
            request_id = %self.request_id,
            method = %self.method,
            uri = %self.uri,
            remote_addr = %self.remote_addr,
            remote_addr_ip = %self.remote_addr_ip,
            remote_addr_port = self.remote_addr_port,
            client_ip = %self.client_ip,
            content_length = self.content_length,
            user_agent = %self.user_agent,
            duration_ms = duration_ms,
            duration = duration_micros,
            status = self.status,
            bytes_sent = bytes_sent,
        );
    }
}

/// A body wrapper that counts bytes as frames are streamed, then emits
/// the access log once the body is fully consumed or dropped.
struct CountingBody {
    inner: Body,
    bytes_sent: u64,
    log_ctx: Option<AccessLogContext>,
}

impl http_body::Body for CountingBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let inner = Pin::new(&mut this.inner);

        match inner.poll_frame(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => {
                // Body stream finished — emit the access log.
                if let Some(ctx) = this.log_ctx.take() {
                    ctx.emit(this.bytes_sent);
                }
                Poll::Ready(None)
            }
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.bytes_sent = this.bytes_sent.saturating_add(data.len() as u64);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(e))) => {
                // Body stream errored — emit the log now rather than
                // deferring to Drop so timing is accurate.
                if let Some(ctx) = this.log_ctx.take() {
                    ctx.emit(this.bytes_sent);
                }
                Poll::Ready(Some(Err(e)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for CountingBody {
    fn drop(&mut self) {
        // If the body is dropped before the stream completes (e.g. client
        // disconnect), still emit the access log with whatever we counted.
        if let Some(ctx) = self.log_ctx.take() {
            ctx.emit(self.bytes_sent);
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_short_values_and_cuts_on_a_char_boundary() {
        assert_eq!(truncate_on_char_boundary("agent/1", 256), "agent/1");
        assert_eq!(truncate_on_char_boundary("abcdef", 3), "abc");
        // `é` is two bytes: a cut inside it backs off to the char before.
        assert_eq!(truncate_on_char_boundary("ab\u{e9}", 3), "ab");
        assert_eq!(truncate_on_char_boundary("ab\u{e9}", 4), "ab\u{e9}");
        let long = "a".repeat(MAX_USER_AGENT_LEN + 10);
        assert_eq!(
            truncate_on_char_boundary(&long, MAX_USER_AGENT_LEN).len(),
            MAX_USER_AGENT_LEN
        );
    }
}

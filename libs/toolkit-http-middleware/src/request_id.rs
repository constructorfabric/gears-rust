//! `x-request-id` handling at the HTTP ingress.
//!
//! - An inbound id that is too long, has characters outside `[A-Za-z0-9._:-]`
//!   or is repeated is dropped; [`SetRequestIdLayer`] with [`MakeReqId`] then
//!   mints an id when the request has none; [`PropagateRequestIdLayer`] copies
//!   it onto the response. [`layer_request_id`] installs all three, outermost.
//! - [`push_req_id_to_extensions`] runs inside the request span: it stores the
//!   id as [`XRequestId`] in the request extensions and scopes it as the
//!   task-local carrier
//!   ([`toolkit_trace_context::with_request_id`]) so outbound `toolkit-http`
//!   calls forward it.

use axum::Router;
use axum::http::{HeaderName, Request};
use axum::{body::Body, middleware::Next, response::Response};
use tower_http::request_id::{
    MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
};

/// The request id of the in-flight request, stored in the request extensions
/// by [`push_req_id_to_extensions`].
#[derive(Clone, Debug)]
pub struct XRequestId(pub String);

/// The `x-request-id` header name.
#[must_use]
pub fn header() -> HeaderName {
    HeaderName::from_static(toolkit_trace_context::X_REQUEST_ID)
}

/// Mints a request id (a `nanoid`) for a request that arrives without one.
#[derive(Clone, Default)]
pub struct MakeReqId;

impl MakeRequestId for MakeReqId {
    fn make_request_id<B>(&mut self, _req: &Request<B>) -> Option<RequestId> {
        let id = nanoid::nanoid!();
        Some(RequestId::new(id.parse().ok()?))
    }
}

/// Middleware that stores `request_id` in Request.extensions and scopes it as
/// the task-local carrier so outbound `toolkit-http` calls forward it.
///
/// It does not record the id on the span: the host's request span reads it
/// from the header when it is created, and [`layer_request_id`], outside the
/// span, has already put a valid id there. Recording it again would duplicate
/// the span field.
pub async fn push_req_id_to_extensions(mut req: Request<Body>, next: Next) -> Response {
    if let Some(rid) = toolkit_trace_context::extract_request_id(req.headers()) {
        // Save for business logic usage
        req.extensions_mut().insert(XRequestId(rid.clone()));
        // Install as the task-local carrier so outbound `toolkit-http` calls
        // (generated contract clients, proxied gears) forward the edge id.
        return toolkit_trace_context::with_request_id(Some(rid), next.run(req)).await;
    }

    next.run(req).await
}

/// Longest inbound `x-request-id` that is kept, in bytes.
pub const MAX_REQUEST_ID_LEN: usize = 128;

/// Whether an inbound `x-request-id` is kept: 1 to [`MAX_REQUEST_ID_LEN`]
/// bytes of `[A-Za-z0-9._:-]`.
#[must_use]
pub fn is_acceptable_request_id(value: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= MAX_REQUEST_ID_LEN
        && value
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Drop an inbound `x-request-id` that is not acceptable (see
/// [`is_acceptable_request_id`]), or that appears more than once, so
/// [`MakeReqId`] mints a replacement. The id lands in logs, spans and
/// downstream requests, so an arbitrary caller value is not trusted.
async fn drop_unacceptable_request_id(mut req: Request<Body>, next: Next) -> Response {
    let headers = req.headers_mut();
    let mut values = headers.get_all(toolkit_trace_context::X_REQUEST_ID).iter();
    let keep = match (values.next(), values.next()) {
        (None, _) => true,
        (Some(value), None) => is_acceptable_request_id(value.as_bytes()),
        (Some(_), Some(_)) => false,
    };
    if !keep {
        headers.remove(toolkit_trace_context::X_REQUEST_ID);
    }
    next.run(req).await
}

/// Install the outermost request-id layers: drop an unacceptable inbound
/// `x-request-id` (see [`is_acceptable_request_id`]), mint one when the request
/// has none ([`SetRequestIdLayer`]), then copy it onto the response
/// ([`PropagateRequestIdLayer`]).
///
/// Call it **after** every other layer (so it wraps them): the request span and
/// the access log then always see an id, including on responses produced by
/// inner layers (`413`, `504`, auth rejections).
pub fn layer_request_id<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let x_request_id = header();
    router
        .layer(PropagateRequestIdLayer::new(x_request_id.clone()))
        .layer(SetRequestIdLayer::new(x_request_id, MakeReqId))
        .layer(axum::middleware::from_fn(drop_unacceptable_request_id))
}

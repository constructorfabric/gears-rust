//! `x-request-id` generation and propagation.
//!
//! [`MakeReqId`] mints an id for `tower_http`'s `SetRequestIdLayer` when the
//! caller sent none; [`push_req_id_to_extensions`] then exposes it to handlers
//! ([`XRequestId`]), records it on the active `http_request` span and scopes it
//! as the task-local carrier outbound `toolkit-http` calls forward.

use axum::http::{HeaderName, Request};
use axum::{body::Body, middleware::Next, response::Response};
use tower_http::request_id::{MakeRequestId, RequestId};

/// The request id the edge accepted or minted, as a request extension.
#[derive(Clone, Debug)]
pub struct XRequestId(pub String);

/// The `x-request-id` header name.
#[must_use]
pub fn header() -> HeaderName {
    HeaderName::from_static(toolkit_trace_context::X_REQUEST_ID)
}

/// [`MakeRequestId`] that mints a `nanoid` for a request without one.
#[derive(Clone, Copy, Debug, Default)]
pub struct MakeReqId;

impl MakeRequestId for MakeReqId {
    fn make_request_id<B>(&mut self, _req: &Request<B>) -> Option<RequestId> {
        // Generate a unique request ID using nanoid
        let id = nanoid::nanoid!();
        Some(RequestId::new(id.parse().ok()?))
    }
}

/// Middleware that stores `request_id` in Request.extensions, records it in the
/// current span, and scopes it as the task-local carrier so outbound
/// `toolkit-http` calls forward it.
pub async fn push_req_id_to_extensions(mut req: Request<Body>, next: Next) -> Response {
    if let Some(rid) = toolkit_trace_context::extract_request_id(req.headers()) {
        // Save for business logic usage
        req.extensions_mut().insert(XRequestId(rid.clone()));
        // Record into the current http span (created by TraceLayer)
        tracing::Span::current().record("request_id", rid.as_str());
        // Install as the task-local carrier so outbound `toolkit-http` calls
        // (generated contract clients, proxied gears) forward the edge id.
        return toolkit_trace_context::with_request_id(Some(rid), next.run(req)).await;
    }

    next.run(req).await
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::middleware::from_fn;
    use axum::routing::get;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt as _;

    fn capturing_app(captured: &Arc<Mutex<Option<String>>>) -> Router {
        let captured_handler = Arc::clone(captured);
        Router::new()
            .route(
                "/x",
                get(move || {
                    let captured_handler = Arc::clone(&captured_handler);
                    async move {
                        *captured_handler.lock().unwrap() =
                            toolkit_trace_context::current_request_id();
                        StatusCode::OK
                    }
                }),
            )
            .layer(from_fn(push_req_id_to_extensions))
    }

    /// Mounted on its own (no `SetRequestIdLayer`), a missing header leaves the
    /// carrier empty. Unreachable in the full router, which always mints an id.
    #[tokio::test]
    async fn leaves_carrier_empty_without_header() {
        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let app = capturing_app(&captured);

        let resp = app
            .oneshot(Request::builder().uri("/x").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert!(captured.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn installs_the_inbound_id_as_the_carrier() {
        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let app = capturing_app(&captured);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/x")
                    .header(header(), "rid-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(captured.lock().unwrap().as_deref(), Some("rid-1"));
    }

    #[test]
    fn minted_ids_are_unique_header_values() {
        let req = Request::builder().body(()).unwrap();
        let a = MakeReqId.make_request_id(&req).unwrap();
        let b = MakeReqId.make_request_id(&req).unwrap();
        assert_ne!(a.header_value(), b.header_value());
    }
}

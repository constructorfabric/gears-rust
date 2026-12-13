//! `x-request-id` generation and propagation.
//!
//! [`layer_request_id`] is the outermost layer: it keeps exactly one acceptable
//! inbound id ([`is_acceptable_request_id`]) or replaces it with one minted by
//! [`MakeReqId`], and pins that id on the response.
//! The shared observability stack records the id when the host creates its
//! span. Standalone [`push_req_id_to_extensions`] fills an existing span field.
//! Both expose [`XRequestId`] and scope the outbound request-id carrier.

use axum::http::{HeaderMap, HeaderName, Request};
use axum::middleware::from_fn;
use axum::{Router, body::Body, middleware::Next, response::Response};
use tower_http::request_id::{MakeRequestId, RequestId};

/// The longest inbound `x-request-id` the edge keeps, in bytes.
pub const MAX_REQUEST_ID_LEN: usize = 128;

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

/// Whether `id` is an `x-request-id` the edge keeps: 1 to
/// [`MAX_REQUEST_ID_LEN`] bytes of `[A-Za-z0-9._:-]`.
#[must_use]
pub fn is_acceptable_request_id(id: &[u8]) -> bool {
    (1..=MAX_REQUEST_ID_LEN).contains(&id.len())
        && id
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The inbound id, if the request carries exactly one acceptable value.
fn accepted_request_id(headers: &HeaderMap) -> Option<RequestId> {
    let mut values = headers.get_all(header()).iter();
    let value = values.next()?;
    (values.next().is_none() && is_acceptable_request_id(value.as_bytes()))
        .then(|| RequestId::new(value.clone()))
}

/// Install the outermost request-id layer on `router`.
///
/// The request keeps exactly one acceptable inbound `x-request-id`; anything
/// else (missing, repeated, over-long, outside the charset) is replaced by an
/// id minted by [`MakeReqId`]. That id is set as the request header and the
/// [`RequestId`] request extension, and overwrites the response header and
/// [`RequestId`] response extension, whatever the inner layers or the handler
/// set there.
pub fn layer_request_id<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.layer(from_fn(set_request_id))
}

async fn set_request_id(mut req: Request<Body>, next: Next) -> Response {
    let id = accepted_request_id(req.headers()).or_else(|| MakeReqId.make_request_id(&req));
    let Some(id) = id else {
        // Unreachable: a minted nanoid is always a valid header value. Never
        // forward an unvetted inbound id.
        req.headers_mut().remove(header());
        return next.run(req).await;
    };
    // `insert` replaces every inbound value.
    req.headers_mut()
        .insert(header(), id.header_value().clone());
    req.extensions_mut().insert(id.clone());

    let mut res = next.run(req).await;
    res.headers_mut()
        .insert(header(), id.header_value().clone());
    res.extensions_mut().insert(id);
    res
}

/// Store the request id in extensions, record it on the current span and
/// scope it for outbound `toolkit-http` calls.
pub async fn push_req_id_to_extensions(req: Request<Body>, next: Next) -> Response {
    if let Some(id) = req.headers().get(header()).and_then(|v| v.to_str().ok()) {
        tracing::Span::current().record("request_id", id);
    }
    scope_request_id(req, next).await
}

/// The shared stack already records the id at span creation.
pub(crate) async fn scope_request_id(mut req: Request<Body>, next: Next) -> Response {
    if let Some(rid) = toolkit_trace_context::extract_request_id(req.headers()) {
        // Save for business logic usage
        req.extensions_mut().insert(XRequestId(rid.clone()));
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
    use axum::Extension;
    use axum::body::to_bytes;
    use axum::http::{HeaderValue, StatusCode};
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

    /// Mounted on its own (without `layer_request_id`), a missing header leaves the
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

    #[derive(Clone)]
    struct Marker(&'static str);

    /// The response header and [`RequestId`] extension carry the ingress id
    /// even when the handler sets conflicting, repeated ones, and the request
    /// extensions reach the handler.
    #[tokio::test]
    async fn the_response_keeps_the_ingress_id_over_handler_values() {
        let app =
            layer_request_id(Router::new().route(
                "/x",
                get(
                    |Extension(rid): Extension<RequestId>,
                     Extension(Marker(m)): Extension<Marker>| async move {
                        let mut headers = HeaderMap::new();
                        headers.append(header(), HeaderValue::from_static("handler-a"));
                        headers.append(header(), HeaderValue::from_static("handler-b"));
                        let handler_id = RequestId::new(HeaderValue::from_static("handler-c"));
                        let seen = format!("{}|{m}", rid.header_value().to_str().unwrap());
                        (headers, Extension(handler_id), seen)
                    },
                ),
            ));

        let cases: [(&[&str], Option<&str>); 3] = [
            (&["rid-1"], Some("rid-1")),
            (&["rid-1", "rid-2"], None),
            (&["bad id"], None),
        ];
        for (inbound, kept) in cases {
            let mut req = Request::builder().uri("/x");
            for value in inbound {
                req = req.header(header(), *value);
            }
            let mut req = req.body(Body::empty()).unwrap();
            req.extensions_mut().insert(Marker("kept"));

            let resp = app.clone().oneshot(req).await.unwrap();
            let echoed: Vec<_> = resp.headers().get_all(header()).iter().cloned().collect();
            assert_eq!(echoed.len(), 1, "{inbound:?}: one id echoed");
            assert_eq!(
                resp.extensions()
                    .get::<RequestId>()
                    .map(RequestId::header_value),
                Some(&echoed[0]),
                "{inbound:?}"
            );
            let id = echoed[0].to_str().unwrap().to_owned();
            match kept {
                Some(kept) => assert_eq!(id, kept),
                None => assert!(
                    is_acceptable_request_id(id.as_bytes()) && !inbound.contains(&id.as_str()),
                    "{inbound:?}: a fresh id replaces the inbound one, got {id:?}"
                ),
            }
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            assert_eq!(body, format!("{id}|kept"), "{inbound:?}");
        }
    }

    #[test]
    fn acceptable_request_ids() {
        let longest = "Z".repeat(MAX_REQUEST_ID_LEN);
        for id in ["Ab0._:-z", longest.as_str()] {
            assert!(is_acceptable_request_id(id.as_bytes()), "{id}");
        }
        let too_long = "a".repeat(MAX_REQUEST_ID_LEN + 1);
        for id in ["", "rid id", "rid;x", "rid-\u{e9}", too_long.as_str()] {
            assert!(!is_acceptable_request_id(id.as_bytes()), "{id}");
        }
    }
}

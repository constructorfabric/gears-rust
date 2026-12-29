//! The ingress observability stack shared by the `api-gateway` gear and the
//! `OoP` server: request id, structured access log and HTTP server metrics.
//!
//! Both hosts install it the same way, around their own request-span layer:
//!
//! ```text
//! router = <host layers: canonical errors, timeout, body limit, auth, ...>;
//! router = layers.layer(router, request_span_layer);
//! ```
//!
//! Every response the inner host layers produce (`413`, `504`, auth
//! rejections, a caught panic) therefore passes through the metrics and the
//! access log, inside the request span and with an `x-request-id`.
//!
//! For a route template in `http.route`, the host also installs
//! [`propagate_matched_path`](crate::http_metrics::propagate_matched_path) as a
//! `route_layer`; responses that never reach a matched route are recorded as
//! `unmatched`.
//!
//! A host that mounts its own health probes on the same router can leave them
//! out of the access log and metrics with
//! a [`HealthProbe`] request extension.
//! Nothing is excluded by default.

use std::convert::Infallible;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::Route;
use http::Method;
use tower::{Layer, Service};

use crate::access_log::access_log_middleware;
use crate::http_metrics::{HttpMetrics, http_metrics_middleware};
use crate::request_id::{layer_request_id, scope_request_id};

/// The ingress observability layers, configured once per router build.
///
/// Without metrics (the default) the
/// stack still sets and propagates the request id and writes the access log.
#[derive(Clone, Default)]
pub struct ObservabilityLayers {
    metrics: Option<Arc<HttpMetrics>>,
}

/// Mark the host's built-in GET probe routes outside the observability
/// layers. Only GET and its implicit HEAD skip
/// access logs and metrics. Other methods (including 405s) remain observable.
#[derive(Clone, Copy, Debug)]
pub struct HealthProbe;

fn is_probe(req: &Request) -> bool {
    matches!(*req.method(), Method::GET | Method::HEAD)
        && req.extensions().get::<HealthProbe>().is_some()
}

async fn access_log_unless_probe(req: Request, next: Next) -> Response {
    if is_probe(&req) {
        next.run(req).await
    } else {
        access_log_middleware(req, next).await
    }
}

async fn http_metrics_unless_probe(
    State(metrics): State<Arc<HttpMetrics>>,
    req: Request,
    next: Next,
) -> Response {
    if is_probe(&req) {
        next.run(req).await
    } else {
        http_metrics_middleware(State(metrics), req, next).await
    }
}

impl ObservabilityLayers {
    /// Request id and access log, no metrics.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Also record HTTP server metrics into `metrics`.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<HttpMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Wrap the host router in request-id handling, the supplied request span,
    /// request-id propagation, access logging and optional metrics, in that order.
    /// The span layer can read the validated or generated id from the header.
    /// [`HealthProbe`] requests skip logging and metrics.
    pub fn layer<S, L>(&self, router: Router<S>, request_span: L) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
        L: Layer<Route> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        let router = match &self.metrics {
            Some(metrics) => router.layer(from_fn_with_state(
                Arc::clone(metrics),
                http_metrics_unless_probe,
            )),
            None => router,
        };
        let router = router
            .layer(from_fn(access_log_unless_probe))
            .layer(from_fn(scope_request_id))
            .layer(request_span);
        layer_request_id(router)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "observability_tests.rs"]
mod tests;

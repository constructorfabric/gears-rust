//! The ingress observability stack shared by the `api-gateway` gear and the
//! `OoP` server: request id, structured access log and HTTP server metrics.
//!
//! Both hosts install it the same way, around their own request-span layer:
//!
//! ```text
//! router = <host layers: canonical errors, timeout, body limit, auth, ...>;
//! router = layers.layer_in_span(router);   // push request id → access log → metrics
//! router = router.layer(<request span>);   // `http_request` span
//! router = ObservabilityLayers::layer_edge(router); // set + propagate `x-request-id`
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

#[cfg(feature = "otel")]
use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn;
#[cfg(feature = "otel")]
use axum::middleware::from_fn_with_state;

use crate::access_log::access_log_middleware;
#[cfg(feature = "otel")]
use crate::http_metrics::{HttpMetrics, http_metrics_middleware};
use crate::request_id::{layer_request_id, push_req_id_to_extensions};

/// The ingress observability layers, configured once per router build.
///
/// Without metrics (the default, and always without the `otel` feature) the
/// stack still sets and propagates the request id and writes the access log.
#[derive(Clone, Default)]
pub struct ObservabilityLayers {
    #[cfg(feature = "otel")]
    metrics: Option<Arc<HttpMetrics>>,
}

impl ObservabilityLayers {
    /// Request id and access log, no metrics.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Also record HTTP server metrics into `metrics`.
    #[cfg(feature = "otel")]
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<HttpMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Install the layers that must run inside the host's request span.
    /// Outermost first: [`push_req_id_to_extensions`] →
    /// [`access_log_middleware`] → [`http_metrics_middleware`] (when
    /// configured).
    ///
    /// Call it after the host's own layers (canonical errors, timeout, body
    /// limit, auth) and before the request-span layer.
    pub fn layer_in_span<S>(&self, router: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        #[cfg(feature = "otel")]
        let router = match &self.metrics {
            Some(metrics) => router.layer(from_fn_with_state(
                Arc::clone(metrics),
                http_metrics_middleware,
            )),
            None => router,
        };
        router
            .layer(from_fn(access_log_middleware))
            .layer(from_fn(push_req_id_to_extensions))
    }

    /// Install the outermost request-id layers (see [`layer_request_id`]).
    /// Call it last, after the request-span layer.
    pub fn layer_edge<S>(router: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        layer_request_id(router)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "observability_tests.rs"]
mod tests;

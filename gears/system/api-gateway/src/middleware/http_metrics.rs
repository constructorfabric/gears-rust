//! HTTP server metrics, re-exported from [`toolkit_http_middleware::http_metrics`]
//! so the `OoP` server and the gateway share one implementation. Kept at this
//! path for existing callers.

pub use toolkit_http_middleware::http_metrics::{
    HttpMetrics, http_metrics_middleware, propagate_matched_path,
};

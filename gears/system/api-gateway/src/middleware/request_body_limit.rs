//! Transport limits apply to the matched local operation, independently of body extractors.

use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, MatchedPath, Request, State},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
};
use http::Method;
use std::{collections::HashMap, sync::Arc};
use toolkit::api::OperationSpec;
use tower::ServiceExt as _;
use tower_http::{body::Limited, limit::RequestBodyLimit};

use super::common::resolve_path;
use crate::config::Defaults;

/// Resolve and log the limits once for both the main and probe routers.
pub fn layers(specs: &[OperationSpec], defaults: &Defaults) -> impl Fn(Router) -> Router {
    let limits = Arc::new(RequestBodyLimits::new(specs, defaults));
    let body_limit = defaults.body_limit_bytes;
    move |router| {
        router
            .layer(from_fn_with_state(Arc::clone(&limits), request_body_limit))
            .layer(DefaultBodyLimit::max(body_limit))
    }
}

struct RequestBodyLimits {
    default: usize,
    by_method: HashMap<Method, HashMap<String, usize>>,
}

impl RequestBodyLimits {
    fn new(specs: &[OperationSpec], defaults: &Defaults) -> Self {
        let mut by_method: HashMap<Method, HashMap<String, usize>> = HashMap::new();
        // A route can exceed the default only as far as the operator allows.
        let cap = defaults
            .max_body_limit_bytes
            .unwrap_or(defaults.body_limit_bytes);
        // Record every operation, so an explicit HEAD keeps its own limit.
        for spec in specs {
            let limit = match spec.max_request_body {
                None => defaults.body_limit_bytes,
                Some(bytes) if bytes > cap => {
                    tracing::warn!(
                        method = %spec.method,
                        path = %spec.path,
                        declared_bytes = bytes,
                        max_bytes = cap,
                        "route body limit capped; raise defaults.max_body_limit_bytes to allow it"
                    );
                    cap
                }
                Some(bytes) => bytes,
            };
            if limit > defaults.body_limit_bytes {
                tracing::info!(
                    method = %spec.method,
                    path = %spec.path,
                    limit_bytes = limit,
                    default_bytes = defaults.body_limit_bytes,
                    "route raises the request body limit"
                );
            }
            by_method
                .entry(spec.method.clone())
                .or_default()
                .insert(spec.path.clone(), limit);
        }
        Self {
            default: defaults.body_limit_bytes,
            by_method,
        }
    }

    fn resolve(&self, request: &Request) -> usize {
        let Some(matched) = request.extensions().get::<MatchedPath>() else {
            return self.default;
        };
        let path = resolve_path(request, matched.as_str());
        let declared = |method: &Method| self.by_method.get(method)?.get(&path).copied();
        declared(request.method())
            // Axum serves an undeclared HEAD with the GET handler, as auth resolves it.
            .or_else(|| {
                (request.method() == Method::HEAD)
                    .then(|| declared(&Method::GET))
                    .flatten()
            })
            .unwrap_or(self.default)
    }
}

async fn request_body_limit(
    State(limits): State<Arc<RequestBodyLimits>>,
    request: Request,
    next: Next,
) -> Response {
    let bytes = limits.resolve(&request);
    // Keep Tower's immediate 413 and its streaming length error. Rebox only at
    // the Axum service boundary, which takes a request with an Axum body.
    let next = next.map_request(|request: http::Request<Limited<Body>>| request.map(Body::new));
    match RequestBodyLimit::new(next, bytes).oneshot(request).await {
        Ok(response) => response.into_response(),
        Err(never) => match never {},
    }
}

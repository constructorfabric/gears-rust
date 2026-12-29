//! Per-operation license requirement check.
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;
use http::Method;
use std::sync::Arc;

use crate::common;
use crate::errors::ApiGatewayRouteError;

/// The global base feature every deployment holds.
const BASE_FEATURE: &str = toolkit_gts::gts_id!("cf.core.lic.feat.v1~cf.core.global.base.v1");

type LicenseKey = (Method, String);

/// License features required per `(method, route template)`.
#[derive(Clone, Default)]
pub struct LicenseRequirementMap {
    requirements: Arc<DashMap<LicenseKey, Vec<String>>>,
}

impl LicenseRequirementMap {
    /// Build the map from `(method, route template, required license names)`
    /// entries; a later entry for the same route replaces an earlier one.
    #[must_use]
    pub fn from_routes<I>(routes: I) -> Self
    where
        I: IntoIterator<Item = (Method, String, Vec<String>)>,
    {
        let requirements = DashMap::new();
        for (method, path, license_names) in routes {
            requirements.insert((method, path), license_names);
        }
        Self {
            requirements: Arc::new(requirements),
        }
    }

    fn get(&self, method: &Method, path: &str) -> Option<Vec<String>> {
        self.requirements
            .get(&(method.clone(), path.to_owned()))
            .map(|v| v.value().clone())
    }
}

/// Refuse a route whose required license features are not held (`403`
/// `LICENSE_FEATURE_REQUIRED`); routes without a requirement pass.
pub async fn license_validation_middleware(
    map: LicenseRequirementMap,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let path = common::policy_path(&req);

    let Some(required) = map.get(&method, &path) else {
        return next.run(req).await;
    };

    // TODO: this is a stub implementation
    // We need first to implement plugin and get its client from client_hub
    // Plugin should provide an interface to get a list of global features (features that are not scoped to particular resource)
    if required.iter().any(|r| r != BASE_FEATURE) {
        // `instance` / `trace_id` are filled by the canonical error
        // middleware (`toolkit::api::canonical_error_middleware`) on the way
        // out — this middleware sits inside its layer.
        return ApiGatewayRouteError::permission_denied()
            .with_reason("LICENSE_FEATURE_REQUIRED")
            .create()
            .into_response();
    }

    next.run(req).await
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::middleware::from_fn;
    use axum::routing::get;
    use tower::ServiceExt as _;

    async fn status_of(map: LicenseRequirementMap, path: &str) -> http::StatusCode {
        let app = Router::new()
            .route("/base", get(|| async { "ok" }))
            .route("/premium", get(|| async { "ok" }))
            .route("/free", get(|| async { "ok" }))
            .layer(from_fn(move |req: Request, next: Next| {
                license_validation_middleware(map.clone(), req, next)
            }));
        app.oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn only_the_base_feature_is_held() {
        let map = LicenseRequirementMap::from_routes([
            (
                Method::GET,
                "/base".to_owned(),
                vec![BASE_FEATURE.to_owned()],
            ),
            (
                Method::GET,
                "/premium".to_owned(),
                vec![
                    toolkit_gts::gts_id!("cf.core.lic.feat.v1~cf.core.global.premium.v1")
                        .to_owned(),
                ],
            ),
        ]);
        assert_eq!(status_of(map.clone(), "/base").await, http::StatusCode::OK);
        assert_eq!(status_of(map.clone(), "/free").await, http::StatusCode::OK);
        assert_eq!(
            status_of(map, "/premium").await,
            http::StatusCode::FORBIDDEN
        );
    }
}

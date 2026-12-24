//! License validation: the shared layer, fed from the gateway's operation specs.
//!
//! The types here keep the gateway's public API (`from_specs`, the middleware
//! signature). They are transparent wrappers: the requirement lookup and the
//! refusal are the shared `toolkit-http-middleware` layer's.
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use toolkit::api::OperationSpec;
use toolkit_http_middleware::license_validation as shared;

/// License features required per `(method, route template)`.
#[derive(Clone)]
pub struct LicenseRequirementMap(shared::LicenseRequirementMap);

impl LicenseRequirementMap {
    /// Build the map from the operations that declare a license requirement.
    #[must_use]
    pub fn from_specs(specs: &[OperationSpec]) -> Self {
        Self(shared::LicenseRequirementMap::from_routes(
            specs.iter().filter_map(|spec| {
                spec.license_requirement.as_ref().map(|req| {
                    (
                        spec.method.clone(),
                        spec.path.clone(),
                        req.license_names.clone(),
                    )
                })
            }),
        ))
    }
}

/// Refuse a route whose required license features are not held (`403`
/// `LICENSE_FEATURE_REQUIRED`); routes without a requirement pass.
pub async fn license_validation_middleware(
    map: LicenseRequirementMap,
    req: Request,
    next: Next,
) -> Response {
    shared::license_validation_middleware(map.0, req, next).await
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::middleware::from_fn;
    use axum::routing::get;
    use http::{Method, StatusCode};
    use toolkit::api::operation_builder::{LicenseReqSpec, RouteTimeout, VendorExtensions};
    use tower::ServiceExt as _;

    fn spec(path: &str, license_names: Option<Vec<String>>) -> OperationSpec {
        OperationSpec {
            method: Method::GET,
            path: path.to_owned(),
            operation_id: None,
            summary: None,
            description: None,
            tags: vec![],
            params: vec![],
            request_body: None,
            responses: vec![],
            handler_id: "test".to_owned(),
            auth: toolkit::api::RouteAuth::Anonymous,
            credential_header: None,
            exposed: true,
            throttling: None,
            allowed_request_content_types: None,
            vendor_extensions: VendorExtensions::default(),
            license_requirement: license_names
                .map(|license_names| LicenseReqSpec { license_names }),
            request_timeout: RouteTimeout::Inherit,
            max_request_body: None,
        }
    }

    /// The gateway map and middleware, mounted as `gear.rs` mounts them, run
    /// the shared check: a route requiring a non-base feature is refused, a
    /// route without a requirement passes.
    #[tokio::test]
    async fn from_specs_feeds_the_shared_check() {
        let map = LicenseRequirementMap::from_specs(&[
            spec(
                "/premium",
                Some(vec![
                    toolkit_gts::gts_id!("cf.core.lic.feat.v1~cf.core.global.premium.v1")
                        .to_owned(),
                ]),
            ),
            spec("/free", None),
        ]);
        let app = Router::new()
            .route("/premium", get(|| async { "ok" }))
            .route("/free", get(|| async { "ok" }))
            .layer(from_fn(move |req: Request, next: Next| {
                license_validation_middleware(map.clone(), req, next)
            }));
        let status = |uri: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status()
            }
        };
        assert_eq!(status("/premium").await, StatusCode::FORBIDDEN);
        assert_eq!(status("/free").await, StatusCode::OK);
    }
}

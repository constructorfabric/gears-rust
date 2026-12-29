//! MIME type validation middleware for enforcing per-operation allowed Content-Type headers
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;
use http::Method;
use std::sync::Arc;

use crate::common;
use crate::errors::ApiGatewayGatewayError;

/// Map from (method, path) to allowed content types
pub type MimeValidationMap = Arc<DashMap<(Method, String), Vec<&'static str>>>;

/// Build the MIME validation map from `(method, route template, allowed
/// content types)` entries; a later entry for the same route replaces an
/// earlier one.
#[must_use]
pub fn mime_validation_map<I>(routes: I) -> MimeValidationMap
where
    I: IntoIterator<Item = (Method, String, Vec<&'static str>)>,
{
    let map = DashMap::new();
    for (method, path, allowed) in routes {
        map.insert((method, path), allowed);
    }
    Arc::new(map)
}

/// Extract and normalize the Content-Type header value.
///
/// Strips parameters like charset from "application/json; charset=utf-8"
/// to just "application/json".
fn extract_content_type(req: &Request) -> Option<String> {
    let ct_header = req.headers().get(http::header::CONTENT_TYPE)?;
    let ct_str = ct_header.to_str().ok()?;
    Some(main_media_type(ct_str).to_owned())
}

/// The media type of a `Content-Type` value without its parameters.
fn main_media_type(content_type: &str) -> &str {
    content_type
        .split(';')
        .next()
        .map_or(content_type, str::trim)
}

/// Create a canonical `invalid_argument` Problem response for an unsupported
/// or missing Content-Type. Routed through the gateway umbrella scope
/// because `invalid_argument` is only available on `#[resource_error]`
/// scopes (no top-level `CanonicalError::*` constructor for this category).
fn create_unsupported_media_type_error(detail: String, reason: &str) -> Response {
    let err = ApiGatewayGatewayError::invalid_argument()
        .with_field_violation("content-type", detail, reason)
        .create();
    err.into_response()
}

/// Validate that the content type is in the allowed list.
///
/// Returns Ok(()) if allowed, Err(Response) with error details if not.
fn validate_content_type(
    content_type: &str,
    allowed_types: &[&str],
    method: &Method,
    path: &str,
) -> Result<(), Box<Response>> {
    if allowed_types.contains(&content_type) {
        return Ok(());
    }

    tracing::warn!(
        method = %method,
        path = %path,
        content_type = content_type,
        allowed_types = ?allowed_types,
        "MIME type not allowed for this endpoint"
    );

    let detail = format!(
        "Content-Type '{}' is not allowed for this endpoint. Allowed types: {}",
        content_type,
        allowed_types.join(", ")
    );

    Err(Box::new(create_unsupported_media_type_error(
        detail,
        "UNSUPPORTED_MEDIA_TYPE",
    )))
}

/// MIME validation middleware
///
/// Checks the Content-Type header against the allowed types configured
/// for the operation. Returns 400 Bad Request with a canonical
/// `invalid_argument` Problem (`field_violations[0].reason` =
/// `UNSUPPORTED_MEDIA_TYPE` or `MISSING_CONTENT_TYPE`) if the content
/// type is not allowed.
pub async fn mime_validation_middleware(
    validation_map: MimeValidationMap,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    // Use MatchedPath extension (set by Axum router) for accurate route matching
    let path = common::policy_path(&req);

    // Check if this operation has MIME validation configured
    let Some(allowed_types) = validation_map.get(&(method.clone(), path.clone())) else {
        // No validation configured - proceed
        return next.run(req).await;
    };

    // Extract and validate Content-Type header
    let Some(content_type) = extract_content_type(&req) else {
        tracing::warn!(
            method = %method,
            path = %path,
            allowed_types = ?allowed_types.value(),
            "Missing Content-Type header for endpoint with MIME validation"
        );

        let detail = format!(
            "Missing Content-Type header. Allowed types: {}",
            allowed_types.join(", ")
        );
        return create_unsupported_media_type_error(detail, "MISSING_CONTENT_TYPE");
    };

    // Validate the content type
    if let Err(error_response) =
        validate_content_type(&content_type, &allowed_types, &method, &path)
    {
        return *error_response;
    }

    // Validation passed - proceed
    next.run(req).await
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn a_later_entry_for_the_same_route_wins() {
        let map = mime_validation_map([
            (
                Method::POST,
                "/files/v1/upload".to_owned(),
                vec!["application/json"],
            ),
            (
                Method::POST,
                "/files/v1/upload".to_owned(),
                vec!["multipart/form-data", "application/pdf"],
            ),
        ]);

        assert_eq!(map.len(), 1);
        let allowed = map
            .get(&(Method::POST, "/files/v1/upload".to_owned()))
            .unwrap();
        assert_eq!(*allowed, ["multipart/form-data", "application/pdf"]);
    }

    /// A route is looked up by its template, so a request to a parameterised
    /// path is validated: a missing or disallowed type is refused with its
    /// reason, an allowed one with parameters passes.
    #[tokio::test]
    async fn templated_routes_are_validated_by_their_template() {
        use axum::Router;
        use axum::body::{Body, to_bytes};
        use axum::middleware::from_fn;
        use axum::routing::post;
        use http::StatusCode;
        use tower::ServiceExt as _;

        let map = mime_validation_map([(
            Method::POST,
            "/files/{id}".to_owned(),
            vec!["application/json"],
        )]);
        let app = Router::new()
            .route("/files/{id}", post(|| async { "ok" }))
            .route_layer(from_fn(move |req: Request, next: Next| {
                mime_validation_middleware(Arc::clone(&map), req, next)
            }));

        for (content_type, status, reason) in [
            (None, StatusCode::BAD_REQUEST, Some("MISSING_CONTENT_TYPE")),
            (
                Some("text/plain"),
                StatusCode::BAD_REQUEST,
                Some("UNSUPPORTED_MEDIA_TYPE"),
            ),
            (
                Some("application/json; charset=utf-8"),
                StatusCode::OK,
                None,
            ),
        ] {
            let mut builder = http::Request::builder()
                .method(Method::POST)
                .uri("/files/42");
            if let Some(value) = content_type {
                builder = builder.header(http::header::CONTENT_TYPE, value);
            }
            let response = app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{content_type:?}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body = String::from_utf8_lossy(&bytes);
            if let Some(reason) = reason {
                assert!(body.contains(reason), "{content_type:?}: {body}");
            }
        }
    }

    #[test]
    fn test_content_type_parameter_stripping() {
        assert_eq!(
            main_media_type("application/json; charset=utf-8"),
            "application/json"
        );
        assert_eq!(
            main_media_type("multipart/form-data; boundary=----WebKitFormBoundary7MA4YWxkTrZu0gW"),
            "multipart/form-data"
        );
        assert_eq!(main_media_type("application/pdf"), "application/pdf");
    }
}

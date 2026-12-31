//! Tests for the API operation builder.

use super::*;
use axum::Json;

// Mock registry for testing: stores operations; records schema names
struct MockRegistry {
    operations: std::sync::Mutex<Vec<OperationSpec>>,
    schemas: std::sync::Mutex<Vec<String>>,
}

impl MockRegistry {
    fn new() -> Self {
        Self {
            operations: std::sync::Mutex::new(Vec::new()),
            schemas: std::sync::Mutex::new(Vec::new()),
        }
    }
}

enum TestLicenseFeatures {
    FeatureA,
    FeatureB,
}
impl AsRef<str> for TestLicenseFeatures {
    fn as_ref(&self) -> &str {
        match self {
            TestLicenseFeatures::FeatureA => "feature_a",
            TestLicenseFeatures::FeatureB => "feature_b",
        }
    }
}
impl LicenseFeature for TestLicenseFeatures {}

impl OpenApiRegistry for MockRegistry {
    fn register_operation(&self, spec: &OperationSpec) {
        if let Ok(mut ops) = self.operations.lock() {
            ops.push(spec.clone());
        }
    }

    fn ensure_schema_raw(
        &self,
        name: &str,
        _schemas: Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) -> String {
        let name = name.to_owned();
        if let Ok(mut s) = self.schemas.lock() {
            s.push(name.clone());
        }
        name
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

async fn test_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status": "ok"}))
}

#[toolkit_macros::api_dto(request)]
struct SampleDtoRequest;

#[toolkit_macros::api_dto(response)]
struct SampleDtoResponse;

/// What `#[derive(QueryParams)]` reports for a list request.
struct MixedList;

impl toolkit_contract::query::QueryParams for MixedList {
    fn openapi_params() -> &'static [toolkit_contract::query::QueryParamSpec] {
        use toolkit_contract::query::QueryParamSpec;
        const fn param(name: &'static str, required: bool, array: bool) -> QueryParamSpec {
            QueryParamSpec {
                name,
                required,
                openapi_type: "string",
                array,
            }
        }
        const {
            &[
                param("$filter", false, false),
                param("$orderby", false, false),
                param("limit", false, false),
                param("cursor", false, false),
                param("include_subtree", true, false),
                param("tag", false, true),
                param("owner", true, false),
            ]
        }
    }

    fn defaulted_params() -> &'static [&'static str] {
        &["include_subtree"]
    }
}

/// Existing routes document what they always did.
#[test]
fn query_params_from_keeps_a_defaulted_parameter_required() {
    let builder = OperationBuilder::<Missing, Missing, (), AuthNotSet>::get("/tests/v1/items")
        .query_params_from::<MixedList>();
    let required: Vec<_> = builder
        .spec
        .params
        .iter()
        .filter(|p| p.required)
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(required, ["include_subtree", "owner"]);
}

#[test]
fn query_params_beside_odata_registers_only_the_gears_own() {
    let builder =
        OperationBuilder::<Missing, Missing, (), AuthNotSet>::get("/tests/v1/items")
            .query_params_beside_odata::<MixedList>(&[("include_subtree", "Also list children")]);

    let params: Vec<_> = builder
        .spec
        .params
        .iter()
        .map(|p| {
            (
                p.name.as_str(),
                p.required,
                p.array,
                p.description.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        params,
        [
            ("include_subtree", false, false, Some("Also list children")),
            ("tag", false, true, None),
            ("owner", true, false, None),
        ]
    );
}

/// The struct is decoded as a whole: without its `limit` a request is refused.
#[test]
fn an_odata_option_that_the_struct_needs_is_documented_as_required() {
    #[derive(serde::Deserialize, toolkit_contract::QueryParams)]
    #[allow(dead_code)]
    struct Needy {
        limit: u32,
        #[serde(rename = "$skiptoken")]
        cursor: String,
        #[serde(rename = "$filter")]
        filter: String,
        owner: String,
    }
    #[derive(serde::Deserialize, toolkit_contract::QueryParams)]
    #[allow(dead_code)]
    struct Defaulted {
        #[serde(default)]
        limit: u32,
        cursor: Option<String>,
    }
    fn required<T: toolkit_contract::query::QueryParams>() -> Vec<String> {
        OperationBuilder::<Missing, Missing, (), AuthNotSet>::get("/tests/v1/items")
            .query_param_typed("limit", false, "", "integer")
            .query_param("cursor", false, "")
            .query_params_beside_odata::<T>(&[])
            .query_param("$filter", false, "")
            .query_param("$select", false, "")
            .require_odata_options_of::<T>()
            .spec
            .params
            .into_iter()
            .filter(|p| p.required)
            .map(|p| p.name)
            .collect()
    }
    assert_eq!(required::<Needy>(), ["limit", "cursor", "owner", "$filter"]);
    assert!(required::<Defaulted>().is_empty());
}

#[test]
fn builder_descriptive_methods() {
    let builder = OperationBuilder::<Missing, Missing, (), AuthNotSet>::get("/tests/v1/test")
        .operation_id("test.get")
        .summary("Test endpoint")
        .description("A test endpoint for validation")
        .tag("test")
        .path_param("id", "Test ID");

    assert_eq!(builder.spec.method, Method::GET);
    assert_eq!(builder.spec.path, "/tests/v1/test");
    assert_eq!(builder.spec.operation_id, Some("test.get".to_owned()));
    assert_eq!(builder.spec.summary, Some("Test endpoint".to_owned()));
    assert_eq!(
        builder.spec.description,
        Some("A test endpoint for validation".to_owned())
    );
    assert_eq!(builder.spec.tags, vec!["test"]);
    assert_eq!(builder.spec.params.len(), 1);
}

#[tokio::test]
async fn builder_with_request_response_and_handler() {
    let registry = MockRegistry::new();
    let router = Router::new();

    let _router = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/test")
        .summary("Test endpoint")
        .json_request::<SampleDtoRequest>(&registry, "optional body") // registers schema
        .anonymous()
        .handler(test_handler)
        .json_response_with_schema::<SampleDtoResponse>(
            &registry,
            http::StatusCode::OK,
            "Success response",
        ) // registers schema
        .register(router, &registry);

    // Verify that the operation was registered
    let ops = registry.operations.lock().unwrap();
    assert_eq!(ops.len(), 1);
    let op = &ops[0];
    assert_eq!(op.method, Method::POST);
    assert_eq!(op.path, "/tests/v1/test");
    assert!(op.request_body.is_some());
    assert!(op.request_body.as_ref().unwrap().required);
    assert_eq!(op.responses.len(), 1);
    assert_eq!(op.responses[0].status, 200);

    // Verify schemas recorded
    let schemas = registry.schemas.lock().unwrap();
    assert!(!schemas.is_empty());
}

#[test]
fn convenience_constructors() {
    let get_builder = OperationBuilder::<Missing, Missing, (), AuthNotSet>::get("/tests/v1/get");
    assert_eq!(get_builder.spec.method, Method::GET);
    assert_eq!(get_builder.spec.path, "/tests/v1/get");

    let post_builder = OperationBuilder::<Missing, Missing, (), AuthNotSet>::post("/tests/v1/post");
    assert_eq!(post_builder.spec.method, Method::POST);
    assert_eq!(post_builder.spec.path, "/tests/v1/post");

    let put_builder = OperationBuilder::<Missing, Missing, (), AuthNotSet>::put("/tests/v1/put");
    assert_eq!(put_builder.spec.method, Method::PUT);
    assert_eq!(put_builder.spec.path, "/tests/v1/put");

    let delete_builder =
        OperationBuilder::<Missing, Missing, (), AuthNotSet>::delete("/tests/v1/delete");
    assert_eq!(delete_builder.spec.method, Method::DELETE);
    assert_eq!(delete_builder.spec.path, "/tests/v1/delete");

    let patch_builder =
        OperationBuilder::<Missing, Missing, (), AuthNotSet>::patch("/tests/v1/patch");
    assert_eq!(patch_builder.spec.method, Method::PATCH);
    assert_eq!(patch_builder.spec.path, "/tests/v1/patch");
}

#[test]
fn normalize_to_axum_path_should_normalize() {
    // Axum 0.8+ uses {param} syntax, same as OpenAPI
    assert_eq!(
        normalize_to_axum_path("/tests/v1/users/{id}"),
        "/tests/v1/users/{id}"
    );
    assert_eq!(
        normalize_to_axum_path("/tests/v1/projects/{project_id}/items/{item_id}"),
        "/tests/v1/projects/{project_id}/items/{item_id}"
    );
    assert_eq!(
        normalize_to_axum_path("/tests/v1/simple"),
        "/tests/v1/simple"
    );
    assert_eq!(
        normalize_to_axum_path("/tests/v1/users/{id}/edit"),
        "/tests/v1/users/{id}/edit"
    );
}

#[test]
fn axum_to_openapi_path_should_convert() {
    // Regular parameters stay the same
    assert_eq!(
        axum_to_openapi_path("/tests/v1/users/{id}"),
        "/tests/v1/users/{id}"
    );
    assert_eq!(
        axum_to_openapi_path("/tests/v1/projects/{project_id}/items/{item_id}"),
        "/tests/v1/projects/{project_id}/items/{item_id}"
    );
    assert_eq!(axum_to_openapi_path("/tests/v1/simple"), "/tests/v1/simple");
    // Wildcards: Axum uses {*path}, OpenAPI uses {path}
    assert_eq!(
        axum_to_openapi_path("/tests/v1/static/{*path}"),
        "/tests/v1/static/{path}"
    );
    assert_eq!(
        axum_to_openapi_path("/tests/v1/files/{*filepath}"),
        "/tests/v1/files/{filepath}"
    );
}

#[test]
fn path_normalization_in_constructors() {
    // Test that paths are kept as-is (Axum 0.8+ uses same {param} syntax)
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/users/{id}");
    assert_eq!(builder.spec.path, "/tests/v1/users/{id}");

    let builder = OperationBuilder::<Missing, Missing, ()>::post(
        "/tests/v1/projects/{project_id}/items/{item_id}",
    );
    assert_eq!(
        builder.spec.path,
        "/tests/v1/projects/{project_id}/items/{item_id}"
    );

    // Simple paths remain unchanged
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/simple");
    assert_eq!(builder.spec.path, "/tests/v1/simple");
}

#[test]
fn standard_errors() {
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .standard_errors(&registry);

    // Should have 1 success response + 7 standard error responses
    // (422 is intentionally omitted — canonical InvalidArgument is 400).
    assert_eq!(builder.spec.responses.len(), 8);

    // Check that all standard error status codes are present
    let statuses: Vec<u16> = builder.spec.responses.iter().map(|r| r.status).collect();
    assert!(statuses.contains(&200)); // success response
    assert!(statuses.contains(&400));
    assert!(statuses.contains(&401));
    assert!(statuses.contains(&403));
    assert!(statuses.contains(&404));
    assert!(statuses.contains(&409));
    assert!(!statuses.contains(&422));
    assert!(statuses.contains(&429));
    assert!(statuses.contains(&500));

    // All error responses should use Problem content type
    let error_responses: Vec<_> = builder
        .spec
        .responses
        .iter()
        .filter(|r| r.status >= 400)
        .collect();

    for resp in error_responses {
        assert_eq!(
            resp.content_type,
            toolkit_canonical_errors::problem::APPLICATION_PROBLEM_JSON
        );
        assert!(resp.schema_name().is_some());
    }
}

#[test]
fn response_header_attaches_to_the_most_recent_response() {
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .json_response(http::StatusCode::ACCEPTED, "Accepted")
        .response_header(ResponseHeaderSpec::new(
            "Location",
            "Resource URI",
            ResponseHeaderType::String,
        ));

    let ok: Vec<_> = builder
        .spec
        .responses
        .iter()
        .filter(|response| response.status == 200)
        .collect();
    let accepted: Vec<_> = builder
        .spec
        .responses
        .iter()
        .filter(|response| response.status == 202)
        .collect();
    assert_eq!(ok.len(), 1);
    assert_eq!(accepted.len(), 1);
    assert!(ok[0].headers.is_empty());
    assert_eq!(accepted[0].headers.len(), 1);
    assert_eq!(accepted[0].headers[0].name, "Location");
}

#[test]
#[should_panic(expected = "response 200 already declares header 'location'")]
fn response_spec_with_headers_rejects_case_insensitive_duplicates_in_batch() {
    let _response = ResponseSpec::new(200, "application/json", "Success", None).with_headers([
        ResponseHeaderSpec::without_description("Location", ResponseHeaderType::String),
        ResponseHeaderSpec::without_description("location", ResponseHeaderType::String),
    ]);
}

#[test]
#[should_panic(expected = "response 200 already declares header 'location'")]
fn response_spec_with_headers_rejects_case_insensitive_existing_duplicate() {
    let _response = ResponseSpec::new(200, "application/json", "Success", None)
        .with_headers([ResponseHeaderSpec::without_description(
            "Location",
            ResponseHeaderType::String,
        )])
        .with_headers([ResponseHeaderSpec::without_description(
            "location",
            ResponseHeaderType::String,
        )]);
}

#[test]
fn redeclared_response_becomes_the_header_target() {
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Original")
        .json_response(http::StatusCode::ACCEPTED, "Accepted")
        .json_response(http::StatusCode::OK, "Replacement")
        .response_header(ResponseHeaderSpec::new(
            "Location",
            "Resource URI",
            ResponseHeaderType::String,
        ));

    assert_eq!(builder.spec.responses.len(), 2);
    assert_eq!(builder.spec.responses.last().unwrap().status, 200);
    assert_eq!(
        builder.spec.responses.last().unwrap().description,
        "Replacement"
    );
    assert_eq!(builder.spec.responses.last().unwrap().headers.len(), 1);
}

#[test]
#[should_panic(expected = "response 200 already declares header 'location'")]
fn response_header_rejects_case_insensitive_duplicates() {
    let _builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .response_header(ResponseHeaderSpec::new(
            "Location",
            "Resource URI",
            ResponseHeaderType::String,
        ))
        .response_header(ResponseHeaderSpec::new(
            "location",
            "Duplicate URI",
            ResponseHeaderType::String,
        ));
}

#[test]
fn replacing_a_response_preserves_its_headers() {
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .problem_response(
            &registry,
            http::StatusCode::TOO_MANY_REQUESTS,
            "Custom rate limit response",
        )
        .response_header(ResponseHeaderSpec::new(
            "Retry-After",
            "Delay before retrying",
            ResponseHeaderType::Integer,
        ))
        .standard_errors(&registry);

    let rate_limited: Vec<_> = builder
        .spec
        .responses
        .iter()
        .filter(|response| response.status == 429)
        .collect();
    assert_eq!(rate_limited.len(), 1);
    assert_eq!(rate_limited[0].description, "Too Many Requests");
    assert_eq!(rate_limited[0].headers.len(), 1);
    assert_eq!(rate_limited[0].headers[0].name, "Retry-After");
    assert_eq!(
        rate_limited[0].headers[0].header_type,
        ResponseHeaderType::Integer
    );
}

/// The additional-response `multipart_json` overload (`upsert_response`) had no
/// caller and no test. A first `json_response` then `.multipart_json::<Item>()`
/// must leave the `200` advertising BOTH media types, with the item `$ref` under
/// `multipart/mixed` (#4740).
#[test]
fn json_then_multipart_json_keeps_both_media_types_on_one_status() {
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/feed")
        .anonymous()
        .handler(test_handler)
        // First response: application/json (the Missing -> Present overload).
        .json_response(http::StatusCode::OK, "A JSON snapshot")
        // Additional response on the SAME 200: the multipart/mixed overload
        // under test (the `Present` `upsert_response` branch).
        .multipart_json::<SampleDtoResponse>(&registry, "A live multipart feed");

    // Two specs for the one status; the registry combines them into a single
    // response object carrying both media-type keys.
    let ok: Vec<_> = builder
        .spec
        .responses
        .iter()
        .filter(|r| r.status == 200)
        .collect();
    assert_eq!(ok.len(), 2, "both media types must be kept: {ok:?}");

    let json = ok
        .iter()
        .find(|r| r.content_type == "application/json")
        .expect("the application/json media type");
    assert!(
        json.schema_name().is_none(),
        "a plain json_response carries no schema",
    );

    let multipart = ok
        .iter()
        .find(|r| r.content_type == "multipart/mixed")
        .expect("the multipart/mixed media type");
    let item = multipart
        .schema_name()
        .expect("multipart/mixed carries the item $ref");
    assert!(
        registry.schemas.lock().unwrap().contains(&item.to_owned()),
        "the item schema `{item}` must be registered",
    );
}

#[test]
fn error_413_is_available_for_extractor_json_operations() {
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .standard_errors(&registry)
        .error_413(&registry)
        .error_415(&registry)
        .error_422(&registry);

    // 1 success + 7 standard errors + the 3 extractor-specific ones.
    assert_eq!(builder.spec.responses.len(), 11);

    let statuses: Vec<u16> = builder.spec.responses.iter().map(|r| r.status).collect();
    assert!(statuses.contains(&413));
    assert!(statuses.contains(&415));
    assert!(statuses.contains(&422));

    for resp in builder.spec.responses.iter().filter(|r| r.status >= 400) {
        assert_eq!(
            resp.content_type,
            toolkit_canonical_errors::problem::APPLICATION_PROBLEM_JSON
        );
        assert!(resp.schema_name().is_some());
    }
}

#[test]
fn authenticated() {
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .authenticated()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    assert_eq!(builder.spec.auth, RouteAuth::Authenticated);
    assert!(!builder.spec.exposed);
}

#[test]
fn every_auth_declaration_classifies_as_its_operation_auth() {
    let authed = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/a")
        .authenticated()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "OK");
    assert_eq!(authed.spec.auth, RouteAuth::Authenticated);
    assert_eq!(authed.spec.credential_header, None);
    let keyed = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/a")
        .authenticated_accepting(CredentialHeader::XApiKey);
    assert_eq!(keyed.spec.auth, RouteAuth::Authenticated);
    assert_eq!(
        keyed.spec.credential_header,
        Some(CredentialHeader::XApiKey)
    );
    let anon = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/a")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "OK");
    assert_eq!(anon.spec.auth, RouteAuth::Anonymous);
    let platform = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/a")
        .platform_authenticated()
        .no_license_required()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "OK");
    assert_eq!(platform.spec.auth, RouteAuth::Platform);
}

#[test]
fn anonymous_is_internal_by_default() {
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    assert_eq!(builder.spec.auth, RouteAuth::Anonymous);
    assert!(!builder.spec.exposed);
}

#[test]
fn exposed_is_independent_of_auth() {
    // Visibility (`exposed`) and auth (`auth`) are orthogonal:
    // an exposed route may be authenticated or anonymous.
    let authed = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/a")
        .exposed()
        .authenticated()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "OK");
    assert_eq!(authed.spec.auth, RouteAuth::Authenticated);
    assert!(authed.spec.exposed);

    let anon = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/b")
        .exposed()
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "OK");
    assert_eq!(anon.spec.auth, RouteAuth::Anonymous);
    assert!(anon.spec.exposed);
}

#[test]
fn internal_routes_are_the_unexposed_and_the_platform_ones() {
    let route = |exposed: bool, auth: RouteAuth| {
        let mut op = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/r")
            .authenticated()
            .handler(test_handler)
            .json_response(http::StatusCode::OK, "OK");
        op.spec.exposed = exposed;
        op.spec.auth = auth;
        op.spec
    };
    assert!(route(false, RouteAuth::Authenticated).is_internal());
    assert!(route(false, RouteAuth::Anonymous).is_internal());
    assert!(route(false, RouteAuth::Platform).is_internal());
    // A platform route is never exposed, even when the flag was set by hand.
    assert!(route(true, RouteAuth::Platform).is_internal());
    assert!(!route(true, RouteAuth::Authenticated).is_internal());
    assert!(!route(true, RouteAuth::Anonymous).is_internal());
}

#[test]
#[allow(deprecated)]
fn deprecated_public_maps_to_anonymous_and_exposed() {
    // The `.public()` shim must set both axes: anonymous (no auth) AND
    // exposed (edge-visible), matching the old single-axis semantics.
    let op = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/ping")
        .public()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "OK");
    assert_eq!(
        op.spec.auth,
        RouteAuth::Anonymous,
        "public route is anonymous"
    );
    assert!(op.spec.exposed, "public route is edge-exposed");
}

#[test]
fn require_license_features_none() {
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .authenticated()
        .require_license_features::<TestLicenseFeatures>([])
        .handler(|| async {})
        .json_response(http::StatusCode::OK, "OK");

    assert!(builder.spec.license_requirement.is_none());
}

#[test]
fn no_license_required_transitions_and_allows_register() {
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .authenticated()
        .no_license_required()
        .handler(|| async {})
        .json_response(http::StatusCode::OK, "OK");

    assert!(builder.spec.license_requirement.is_none());
    assert!(!builder.spec.exposed);
}

#[test]
fn require_license_features_one() {
    let feature = TestLicenseFeatures::FeatureA;

    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .authenticated()
        .require_license_features([&feature])
        .handler(|| async {})
        .json_response(http::StatusCode::OK, "OK");

    let license_req = builder
        .spec
        .license_requirement
        .as_ref()
        .expect("Should have license requirement");
    assert_eq!(license_req.license_names, vec!["feature_a".to_owned()]);
}

#[test]
fn require_license_features_many() {
    let feature_a = TestLicenseFeatures::FeatureA;
    let feature_b = TestLicenseFeatures::FeatureB;

    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .authenticated()
        .require_license_features([&feature_a, &feature_b])
        .handler(|| async {})
        .json_response(http::StatusCode::OK, "OK");

    let license_req = builder
        .spec
        .license_requirement
        .as_ref()
        .expect("Should have license requirement");
    assert_eq!(
        license_req.license_names,
        vec!["feature_a".to_owned(), "feature_b".to_owned()]
    );
}

#[tokio::test]
async fn public_does_not_require_license_features_and_can_register() {
    let registry = MockRegistry::new();
    let router = Router::new();

    let _router = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .register(router, &registry);

    let ops = registry.operations.lock().unwrap();
    assert_eq!(ops.len(), 1);
    assert!(ops[0].license_requirement.is_none());
}

#[test]
fn with_400_validation_error() {
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/test")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::CREATED, "Created")
        .with_400_validation_error(&registry);

    // Should have success response + validation error response
    assert_eq!(builder.spec.responses.len(), 2);

    let validation_response = builder
        .spec
        .responses
        .iter()
        .find(|r| r.status == 400)
        .expect("Should have 400 response");

    assert_eq!(validation_response.description, "Validation Error");
    assert_eq!(
        validation_response.content_type,
        toolkit_canonical_errors::problem::APPLICATION_PROBLEM_JSON
    );
    assert!(validation_response.schema_name().is_some());
}

#[test]
fn allow_content_types_with_existing_request_body() {
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/test")
        .json_request::<SampleDtoRequest>(&registry, "Test request")
        .allow_content_types(&["application/json", "application/xml"])
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    // allowed_content_types should be on OperationSpec, not RequestBodySpec
    assert!(builder.spec.request_body.is_some());
    assert!(builder.spec.allowed_request_content_types.is_some());
    let allowed = builder.spec.allowed_request_content_types.as_ref().unwrap();
    assert_eq!(allowed.len(), 2);
    assert!(allowed.contains(&"application/json"));
    assert!(allowed.contains(&"application/xml"));
}

#[test]
fn allow_content_types_without_existing_request_body() {
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/test")
        .allow_content_types(&["multipart/form-data"])
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    // Should NOT create synthetic request body, only set allowed_request_content_types
    assert!(builder.spec.request_body.is_none());
    assert!(builder.spec.allowed_request_content_types.is_some());
    let allowed = builder.spec.allowed_request_content_types.as_ref().unwrap();
    assert_eq!(allowed.len(), 1);
    assert!(allowed.contains(&"multipart/form-data"));
}

#[test]
fn allow_content_types_can_be_chained() {
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/test")
        .operation_id("test.post")
        .summary("Test endpoint")
        .json_request::<SampleDtoRequest>(&registry, "Test request")
        .allow_content_types(&["application/json"])
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .problem_response(
            &registry,
            http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Unsupported Media Type",
        );

    assert_eq!(builder.spec.operation_id, Some("test.post".to_owned()));
    assert!(builder.spec.request_body.is_some());
    assert!(builder.spec.allowed_request_content_types.is_some());
    assert_eq!(builder.spec.responses.len(), 2);
}

#[test]
fn multipart_file_request() {
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/upload")
        .operation_id("test.upload")
        .summary("Upload file")
        .multipart_file_request("file", Some("Upload a file"))
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    // Should set request body with multipart/form-data
    assert!(builder.spec.request_body.is_some());
    let rb = builder.spec.request_body.as_ref().unwrap();
    assert_eq!(rb.content_type, "multipart/form-data");
    assert!(rb.description.is_some());
    assert!(rb.description.as_ref().unwrap().contains("file"));
    assert!(rb.required);

    // Should use MultipartFile schema variant
    assert_eq!(
        rb.schema,
        RequestBodySchema::MultipartFile {
            field_name: "file".to_owned()
        }
    );

    // Should also set allowed_request_content_types
    assert!(builder.spec.allowed_request_content_types.is_some());
    let allowed = builder.spec.allowed_request_content_types.as_ref().unwrap();
    assert_eq!(allowed.len(), 1);
    assert!(allowed.contains(&"multipart/form-data"));
}

#[test]
fn multipart_file_request_without_description() {
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/upload")
        .multipart_file_request("file", None)
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    assert!(builder.spec.request_body.is_some());
    let rb = builder.spec.request_body.as_ref().unwrap();
    assert_eq!(rb.content_type, "multipart/form-data");
    assert!(rb.description.is_none());
    assert_eq!(
        rb.schema,
        RequestBodySchema::MultipartFile {
            field_name: "file".to_owned()
        }
    );
}

#[test]
fn octet_stream_request() {
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/upload")
        .operation_id("test.upload")
        .summary("Upload raw file")
        .octet_stream_request(Some("Raw file bytes"))
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    // Should set request body with application/octet-stream
    assert!(builder.spec.request_body.is_some());
    let rb = builder.spec.request_body.as_ref().unwrap();
    assert_eq!(rb.content_type, "application/octet-stream");
    assert_eq!(rb.description, Some("Raw file bytes".to_owned()));
    assert!(rb.required);

    // Should use Binary schema variant
    assert_eq!(rb.schema, RequestBodySchema::Binary);

    // Should also set allowed_request_content_types
    assert!(builder.spec.allowed_request_content_types.is_some());
    let allowed = builder.spec.allowed_request_content_types.as_ref().unwrap();
    assert_eq!(allowed.len(), 1);
    assert!(allowed.contains(&"application/octet-stream"));
}

#[test]
fn octet_stream_request_without_description() {
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/upload")
        .octet_stream_request(None)
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    assert!(builder.spec.request_body.is_some());
    let rb = builder.spec.request_body.as_ref().unwrap();
    assert_eq!(rb.content_type, "application/octet-stream");
    assert!(rb.description.is_none());
    assert_eq!(rb.schema, RequestBodySchema::Binary);
}

#[test]
fn json_request_uses_ref_schema() {
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/test")
        .json_request::<SampleDtoRequest>(&registry, "Test request body")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success");

    assert!(builder.spec.request_body.is_some());
    let rb = builder.spec.request_body.as_ref().unwrap();
    assert_eq!(rb.content_type, "application/json");

    // Should use Ref schema variant with the registered schema name
    match &rb.schema {
        RequestBodySchema::Ref { schema_name } => {
            assert!(!schema_name.is_empty());
        }
        _ => panic!("Expected RequestBodySchema::Ref for JSON request"),
    }
}

#[test]
fn response_content_types_must_not_contain_parameters() {
    // This test ensures OpenAPI correctness: media type keys cannot include
    // parameters like "; charset=utf-8"
    let registry = MockRegistry::new();
    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/test")
        .operation_id("test.content_type_purity")
        .summary("Test response content types")
        .json_request::<SampleDtoRequest>(&registry, "Test")
        .anonymous()
        .handler(test_handler)
        .text_response(http::StatusCode::OK, "Text", "text/plain")
        .text_response(http::StatusCode::OK, "Markdown", "text/markdown")
        .html_response(http::StatusCode::OK, "HTML")
        .json_response(http::StatusCode::OK, "JSON")
        .problem_response(&registry, http::StatusCode::BAD_REQUEST, "Error");

    // Verify no response content_type contains semicolon (parameter separator)
    for response in &builder.spec.responses {
        assert!(
            !response.content_type.contains(';'),
            "Response content_type '{}' must not contain parameters. \
             Use pure media type without charset or other parameters. \
             OpenAPI media type keys cannot include parameters.",
            response.content_type
        );
    }
}

#[test]
fn an_enum_query_param_carries_its_values_and_leaves_the_others_alone() {
    let builder = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/test")
        .query_param_enum("status", false, "which ones", ["open", "closed"])
        .query_param_typed("limit", false, "how many", "integer")
        .query_param("cursor", false, "where from");

    let by_name = |name: &str| {
        builder
            .spec
            .params
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("{name} must be declared"))
            .clone()
    };

    let status = by_name("status");
    assert_eq!(status.enum_values, ["open", "closed"]);
    assert_eq!(
        status.param_type, "string",
        "a closed set is still a string; the values are what narrow it"
    );

    let limit = by_name("limit");
    assert_eq!(limit.param_type, "integer");
    assert!(limit.enum_values.is_empty());

    let cursor = by_name("cursor");
    assert_eq!(cursor.param_type, "string");
    assert!(cursor.enum_values.is_empty());
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ServedOpsField {
    Label,
    Code,
    Amount,
}

impl toolkit_odata::filter::FilterField for ServedOpsField {
    const FIELDS: &'static [Self] = &[Self::Label, Self::Code, Self::Amount];

    fn name(&self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::Code => "code",
            Self::Amount => "amount",
        }
    }

    fn kind(&self) -> toolkit_odata::filter::FieldKind {
        match self {
            Self::Label | Self::Code => toolkit_odata::filter::FieldKind::String,
            Self::Amount => toolkit_odata::filter::FieldKind::I64,
        }
    }

    fn published_ops(&self) -> Option<&'static [toolkit_odata::filter::FilterOp]> {
        use toolkit_odata::filter::FilterOp;

        match self {
            Self::Code => Some(&[FilterOp::In, FilterOp::Eq]),
            Self::Label | Self::Amount => None,
        }
    }
}

fn split_ops(joined: &str) -> Vec<String> {
    joined.split('|').map(ToOwned::to_owned).collect()
}

#[test]
fn a_field_names_the_operators_its_endpoint_serves() {
    let registry = MockRegistry::new();
    let _router = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/items")
        .with_odata_filter::<ServedOpsField>()
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .register(Router::new(), &registry);

    let ops = registry.operations.lock().unwrap();
    let spec = &ops[0];
    let description = spec
        .params
        .iter()
        .find(|param| param.name == "$filter")
        .unwrap()
        .description
        .as_deref()
        .unwrap();

    // A string with no override publishes the parser table. `code` names
    // in and eq, in that order: the reverse of the parser table, so a
    // contract filtered from the table would read `eq|in` and fail here.
    let plain = "eq|ne|contains|startswith|endswith|in";
    let narrowed = "in|eq";
    let description_expected = format!(
        "OData v4 filter expression\n- label: {plain}\n- code: {narrowed}\n- amount: eq|ne|gt|ge|lt|le|in"
    );
    assert_eq!(description, description_expected);

    let allowed = &spec
        .vendor_extensions
        .x_odata_filter
        .as_ref()
        .unwrap()
        .allowed_fields;
    assert_eq!(allowed.get("label").unwrap(), &split_ops(plain));
    assert_eq!(allowed.get("code").unwrap(), &split_ops(narrowed));
    // An integer with no override keeps the parser table for that kind.
    assert_eq!(
        allowed.get("amount").unwrap(),
        &split_ops("eq|ne|gt|ge|lt|le|in")
    );
}

/// One field whose `published_ops` breaks its contract one way per `CASE`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct BadOpsField<const CASE: u8>;

const EMPTY_OPS: u8 = 0;
const WIDENED_OPS: u8 = 1;
const REPEATED_OPS: u8 = 2;

impl<const CASE: u8> toolkit_odata::filter::FilterField for BadOpsField<CASE> {
    const FIELDS: &'static [Self] = &[Self];

    fn name(&self) -> &'static str {
        "code"
    }

    fn kind(&self) -> toolkit_odata::filter::FieldKind {
        toolkit_odata::filter::FieldKind::String
    }

    fn published_ops(&self) -> Option<&'static [toolkit_odata::filter::FilterOp]> {
        use toolkit_odata::filter::FilterOp;

        match CASE {
            EMPTY_OPS => Some(&[]),
            WIDENED_OPS => Some(&[FilterOp::Eq, FilterOp::Gt]),
            REPEATED_OPS => Some(&[FilterOp::Eq, FilterOp::Eq]),
            _ => None,
        }
    }
}

fn register_filter<F: toolkit_odata::filter::FilterField>() {
    let registry = MockRegistry::new();
    let _router = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/items")
        .with_odata_filter::<F>()
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .register(Router::new(), &registry);
}

#[test]
#[should_panic(
    expected = "/tests/v1/items declares an invalid published_ops: field `code` publishes no \
                operators"
)]
fn an_empty_published_ops_is_refused_at_registration() {
    register_filter::<BadOpsField<EMPTY_OPS>>();
}

#[test]
#[should_panic(
    expected = "/tests/v1/items declares an invalid published_ops: field `code` publishes `gt`, \
                which its kind String does not allow"
)]
fn a_published_op_the_kind_refuses_is_refused_at_registration() {
    register_filter::<BadOpsField<WIDENED_OPS>>();
}

#[test]
#[should_panic(
    expected = "/tests/v1/items declares an invalid published_ops: field `code` publishes `eq` \
                twice"
)]
fn a_repeated_published_op_is_refused_at_registration() {
    register_filter::<BadOpsField<REPEATED_OPS>>();
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum SortableField {
    Name,
    Region,
    CreatedAt,
}

impl toolkit_odata::filter::FilterField for SortableField {
    const FIELDS: &'static [Self] = &[Self::Name, Self::Region, Self::CreatedAt];

    fn name(&self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Region => "region",
            Self::CreatedAt => "created_at",
        }
    }

    fn kind(&self) -> toolkit_odata::filter::FieldKind {
        match self {
            Self::Name | Self::Region => toolkit_odata::filter::FieldKind::String,
            Self::CreatedAt => toolkit_odata::filter::FieldKind::DateTimeUtc,
        }
    }

    fn orderable(&self) -> bool {
        !matches!(self, Self::Region)
    }
}

#[test]
fn a_filter_only_field_is_left_out_of_the_orderby_contract() {
    let registry = MockRegistry::new();
    let _router = OperationBuilder::<Missing, Missing, ()>::get("/tests/v1/items")
        .with_odata_filter::<SortableField>()
        .with_odata_orderby::<SortableField>()
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "Success")
        .register(Router::new(), &registry);

    let ops = registry.operations.lock().unwrap();
    let spec = &ops[0];
    let description = spec
        .params
        .iter()
        .find(|param| param.name == "$orderby")
        .unwrap()
        .description
        .as_deref()
        .unwrap();
    assert_eq!(
        description,
        "OData v4 orderby expression\n- name asc\n- name desc\n- created_at asc\n- created_at desc"
    );

    let allowed = &spec
        .vendor_extensions
        .x_odata_orderby
        .as_ref()
        .unwrap()
        .allowed_fields;
    assert_eq!(
        allowed,
        &["name asc", "name desc", "created_at asc", "created_at desc"]
    );

    // Still filterable: the flag narrows `$orderby` only.
    assert!(
        spec.vendor_extensions
            .x_odata_filter
            .as_ref()
            .unwrap()
            .allowed_fields
            .contains_key("region")
    );
}

#[test]
fn rest_route_options_name_body_limits_by_operation_and_report_unknown_ones() {
    let options = RestRouteOptions::default()
        .body_limit("evaluate_batch", 1024)
        .body_limit("evaluate_bacth", 2048);
    assert_eq!(options.body_limit_for("evaluate_batch"), Some(1024));
    assert_eq!(options.body_limit_for("evaluate"), None);
    assert_eq!(
        options.check_operations(&["evaluate", "evaluate_batch"]),
        Err(UnknownOperations(vec!["evaluate_bacth".to_owned()]))
    );
    RestRouteOptions::default()
        .body_limit("evaluate_batch", 1024)
        .check_operations(&["evaluate", "evaluate_batch"])
        .unwrap();
}

#[test]
fn rest_route_options_name_problem_statuses_by_operation() {
    let options = RestRouteOptions::default()
        .problem_status("exchange", http::StatusCode::NOT_IMPLEMENTED)
        .problem_status("exchange", http::StatusCode::SERVICE_UNAVAILABLE)
        .problem_status("exchange", http::StatusCode::NOT_IMPLEMENTED)
        .problem_status("authenticate", http::StatusCode::UNPROCESSABLE_ENTITY);

    assert_eq!(
        options.problem_statuses_for("exchange").collect::<Vec<_>>(),
        vec![
            http::StatusCode::NOT_IMPLEMENTED,
            http::StatusCode::SERVICE_UNAVAILABLE
        ],
        "deduplicated, ascending"
    );
    assert_eq!(options.problem_statuses_for("other").count(), 0);
}

#[test]
fn check_operations_also_covers_operations_named_only_for_problem_statuses() {
    let options = RestRouteOptions::default()
        .body_limit("authenticate", 64)
        .problem_status("exchnage", http::StatusCode::NOT_IMPLEMENTED)
        .problem_status("authenticate", http::StatusCode::UNSUPPORTED_MEDIA_TYPE);

    assert_eq!(
        options.check_operations(&["authenticate", "exchange"]),
        Err(UnknownOperations(vec!["exchnage".to_owned()]))
    );
}

#[test]
fn route_options_document_problem_statuses_and_the_body_limit_on_that_operation_only() {
    let registry = MockRegistry::new();
    let options = RestRouteOptions::default()
        .body_limit("authenticate", 64)
        .problem_status("authenticate", http::StatusCode::UNSUPPORTED_MEDIA_TYPE)
        .problem_status("authenticate", http::StatusCode::SERVICE_UNAVAILABLE)
        .problem_status("exchange", http::StatusCode::NOT_IMPLEMENTED);

    let builder = OperationBuilder::<Missing, Missing, ()>::post("/tests/v1/authenticate")
        .anonymous()
        .handler(test_handler)
        .json_response(http::StatusCode::OK, "OK")
        .standard_errors(&registry)
        .route_options("authenticate", &options, &registry);

    let problem_statuses: Vec<(u16, &str, &str)> = builder
        .spec
        .responses
        .iter()
        .filter(|r| r.content_type == problem::APPLICATION_PROBLEM_JSON)
        .map(|r| (r.status, r.content_type, r.description.as_str()))
        .collect();
    for expected in [
        (413, "Payload Too Large"),
        (415, "Unsupported Media Type"),
        (503, "Service Unavailable"),
        // standard errors stay
        (400, "Bad Request"),
        (500, "Internal Server Error"),
    ] {
        assert!(
            problem_statuses
                .iter()
                .any(|(s, _, d)| (*s, *d) == expected),
            "{expected:?} in {problem_statuses:?}"
        );
    }
    assert!(
        !problem_statuses.iter().any(|(s, _, _)| *s == 501),
        "a status configured for another operation stays off this one"
    );
    for r in &builder.spec.responses {
        if r.status >= 400 {
            assert!(
                matches!(&r.schema, Some(ResponseSchema::Ref { schema_name }) if schema_name == "Problem"),
                "{} references the Problem schema",
                r.status
            );
        }
    }
}

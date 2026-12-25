//! MIME type validation: the shared layer, fed from the gateway's operation specs.
pub use toolkit_http_middleware::mime_validation::*;

use toolkit::api::OperationSpec;

/// Build the MIME validation map from the operations that declare allowed
/// request content types.
#[must_use]
pub fn build_mime_validation_map(specs: &[OperationSpec]) -> MimeValidationMap {
    mime_validation_map(specs.iter().filter_map(|spec| {
        spec.allowed_request_content_types
            .as_ref()
            .map(|allowed| (spec.method.clone(), spec.path.clone(), allowed.clone()))
    }))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use http::Method;
    use toolkit::api::operation_builder::{
        RequestBodySchema, RequestBodySpec, RouteTimeout, VendorExtensions,
    };

    fn spec(path: &str, allowed: Option<Vec<&'static str>>) -> OperationSpec {
        OperationSpec {
            method: Method::POST,
            path: path.to_owned(),
            operation_id: None,
            summary: None,
            description: None,
            tags: vec![],
            params: vec![],
            request_body: Some(RequestBodySpec {
                content_type: "multipart/form-data",
                description: None,
                schema: RequestBodySchema::MultipartFile {
                    field_name: "file".to_owned(),
                },
                required: true,
            }),
            responses: vec![],
            handler_id: "test".to_owned(),
            auth: toolkit::api::RouteAuth::Anonymous,
            credential_header: None,
            exposed: false,
            license_requirement: None,
            request_timeout: RouteTimeout::Inherit,
            max_request_body: None,
            throttling: None,
            allowed_request_content_types: allowed,
            vendor_extensions: VendorExtensions::default(),
        }
    }

    #[test]
    fn only_operations_declaring_content_types_are_mapped() {
        let map = build_mime_validation_map(&[
            spec(
                "/files/v1/upload",
                Some(vec!["multipart/form-data", "application/pdf"]),
            ),
            spec("/files/v1/free", None),
        ]);

        assert_eq!(map.len(), 1);
        let allowed = map
            .get(&(Method::POST, "/files/v1/upload".to_owned()))
            .unwrap();
        assert_eq!(*allowed, ["multipart/form-data", "application/pdf"]);
    }
}

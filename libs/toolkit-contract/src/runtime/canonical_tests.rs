use super::*;

#[test]
fn problem_not_found_preserves_category() {
    let original = toolkit_canonical_errors::Problem::from_error(
        &CanonicalError::try_from(synth_problem(ProblemCategory::NotFound, "missing")).unwrap(),
    )
    .unwrap();
    let err: CanonicalError = TransportError::problem(original).into();
    assert!(matches!(err, CanonicalError::NotFound { .. }));
}

#[test]
fn transport_timeout_is_deadline_exceeded_with_504() {
    let err: CanonicalError =
        TransportError::Timeout(std::time::Duration::from_millis(1500)).into();

    assert!(
        matches!(err, CanonicalError::DeadlineExceeded { .. }),
        "a transport deadline is not an internal fault: {err:?}"
    );
    assert_eq!(err.status_code(), 504);
    let problem = Problem::from_error(&err).unwrap();
    assert_eq!(problem.status, Some(504));
    assert_eq!(
        problem.context["resource_type"],
        "gts.cf.core.contract.transport.v1~"
    );
}

#[test]
fn http_404_fallback_yields_not_found() {
    let err: CanonicalError = TransportError::HttpStatus {
        status: 404,
        body: "missing".into(),
        retry_after: None,
    }
    .into();
    assert!(matches!(err, CanonicalError::NotFound { .. }));
}

#[test]
fn a_plaintext_gateway_failure_is_service_unavailable() {
    for status in [502, 503, 504] {
        let err: CanonicalError = TransportError::HttpStatus {
            status,
            body: "<html>bad gateway</html>".into(),
            retry_after: None,
        }
        .into();
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "HTTP {status} is an unavailable provider, not an internal fault"
        );
    }
    let err: CanonicalError = TransportError::HttpStatus {
        status: 500,
        body: "boom".into(),
        retry_after: None,
    }
    .into();
    assert!(
        matches!(err, CanonicalError::Internal { .. }),
        "500 stays internal"
    );
}

#[test]
fn http_status_to_canonical_does_not_panic_on_multibyte_char_at_boundary() {
    // 199 ASCII bytes + a 3-byte UTF-8 char straddling byte 200 — a raw
    // `&body[..200]` slice would panic since byte 200 falls inside it.
    let body = format!("{}€", "a".repeat(199));
    assert_eq!(body.len(), 202);
    let err: CanonicalError = TransportError::HttpStatus {
        status: 403,
        body,
        retry_after: None,
    }
    .into();
    assert!(matches!(err, CanonicalError::PermissionDenied { .. }));
}

#[test]
fn overloaded_maps_to_service_unavailable_with_detail() {
    // A locally-shed request (concurrency limiter) is surfaced as a
    // retryable service-unavailable, with the shed named in the detail so
    // operators can tell it apart from an upstream 503.
    let err: CanonicalError = TransportError::Overloaded.into();
    let problem = Problem::from_error(&err).expect("problem from overloaded");
    assert_eq!(problem.status, Some(503));
    assert!(
        problem.detail.contains("concurrency limit reached"),
        "detail names the shed: {}",
        problem.detail
    );
}

#[test]
fn http_403_fallback_yields_permission_denied() {
    let err: CanonicalError = TransportError::HttpStatus {
        status: 403,
        body: "nope".into(),
        retry_after: None,
    }
    .into();
    assert!(matches!(err, CanonicalError::PermissionDenied { .. }));
}

#[test]
fn http_409_fallback_yields_already_exists() {
    let err: CanonicalError = TransportError::HttpStatus {
        status: 409,
        body: "dup".into(),
        retry_after: None,
    }
    .into();
    assert!(matches!(err, CanonicalError::AlreadyExists { .. }));
}

#[cfg(feature = "grpc-client")]
#[test]
fn grpc_not_found_preserves_category() {
    let err: CanonicalError = TransportError::Grpc {
        code: tonic::Code::NotFound,
        message: "missing".into(),
    }
    .into();
    assert!(matches!(err, CanonicalError::NotFound { .. }));
}

#[cfg(feature = "grpc-client")]
#[test]
fn grpc_already_exists_preserves_category() {
    let err: CanonicalError = TransportError::Grpc {
        code: tonic::Code::AlreadyExists,
        message: "dup".into(),
    }
    .into();
    assert!(matches!(err, CanonicalError::AlreadyExists { .. }));
}

#[cfg(feature = "grpc-client")]
#[test]
fn grpc_permission_denied_preserves_category() {
    let err: CanonicalError = TransportError::Grpc {
        code: tonic::Code::PermissionDenied,
        message: "nope".into(),
    }
    .into();
    assert!(matches!(err, CanonicalError::PermissionDenied { .. }));
}

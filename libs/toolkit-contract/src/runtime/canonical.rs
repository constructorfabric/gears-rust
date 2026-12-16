//! Conversion from [`TransportError`] into [`toolkit_canonical_errors::CanonicalError`].
//!
//! Lives in `toolkit-contract` (not in `toolkit-canonical-errors`) so the
//! canonical-errors crate stays a leaf in the workspace dep graph. Gated
//! behind the `canonical-errors` feature.
//!
//! # Mapping policy
//!
//! When the peer participates in the canonical-errors envelope (RFC 9457
//! `Problem` with a `gts://...` `type` URI, either inline on the HTTP
//! response body or attached as the `x-toolkit-problem-bin` gRPC trailer),
//! the typed `CanonicalError::*` variant is recovered via
//! [`toolkit_canonical_errors::CanonicalError::try_from(Problem)`]. Resource
//! info (`resource_type`, `resource_name`) is pulled out of
//! `Problem.context` so callers can `matches!(err, CanonicalError::NotFound
//! { .. })` after the conversion.
//!
//! Fallbacks for peers that don't speak the envelope:
//! - [`TransportError::HttpStatus`]: resource-scoped statuses (404 / 409 /
//!   403) construct the matching variant with `resource_type = "unknown"`
//!   and `resource_name = "unknown"` via a synthetic `Problem`. Gateway
//!   statuses keep their category: 429 becomes `ResourceExhausted`, with the
//!   parsed `Retry-After` as the quota violation's retry hint, and 504
//!   becomes `DeadlineExceeded`. Their public detail is fixed text: the body
//!   of a gateway response never reaches the caller. Other statuses without
//!   a dedicated mapping (500, 502, ...) become `Internal`, whose detail is a
//!   server-side diagnostic only.
//! - [`TransportError::Grpc`]: resource-scoped codes (`NotFound`,
//!   `AlreadyExists`, `PermissionDenied`) likewise construct the matching
//!   variant with synthetic "unknown" resource info.
//! - Other categories (Internal, Unavailable, Unauthenticated, ...) map
//!   directly via the canonical category mapping.
//!
//! A [`TransportError::Timeout`] (the client's own deadline, on REST and on
//! gRPC, where a fired channel deadline maps to it) becomes
//! `DeadlineExceeded`. Whether the request reached the peer is not stated
//! yet; that is the `dispatch` work of #6495.

use std::time::Duration;

use toolkit_canonical_errors::{CanonicalError, Problem, ProblemCategory};

use crate::runtime::transport_error::TransportError;

impl From<TransportError> for CanonicalError {
    fn from(err: TransportError) -> Self {
        match err {
            TransportError::Problem {
                problem,
                retry_after,
            } => problem_to_canonical(*problem, retry_after),
            TransportError::HttpStatus {
                status,
                body,
                retry_after,
            } => http_status_to_canonical(status, &body, retry_after),
            #[cfg(feature = "grpc-client")]
            TransportError::Grpc { code, message } => grpc_code_to_canonical(code, message),
            TransportError::Network(_msg) => CanonicalError::service_unavailable().create(),
            // The client's own concurrency limiter shed this request before it
            // was sent: the local client is saturated. Surfaced as
            // service-unavailable (the caller's dependency is momentarily
            // overloaded), with the cause named in the detail.
            TransportError::Overloaded => CanonicalError::service_unavailable()
                .with_detail("client concurrency limit reached (request shed before send)")
                .create(),
            // Provider not registered / no live instance: same canonical shape
            // as a network failure — retryable service-unavailable. Keep the
            // gear name in the detail so operators can triage which dependency
            // failed to resolve.
            TransportError::Unresolved { gear } => CanonicalError::service_unavailable()
                .with_detail(format!("provider `{gear}` is not resolvable"))
                .create(),
            TransportError::CircuitOpen { retry_after } => CanonicalError::service_unavailable()
                .with_retry_after_seconds(retry_after.as_secs().max(1))
                .with_detail("circuit breaker open: recent calls to the provider failed")
                .create(),
            // The client's own deadline elapsed before the response was
            // complete: the same category a gateway 504 gets. The duration is
            // our own configuration, not peer text, so it may stay in the
            // detail.
            TransportError::Timeout(d) => deadline_exceeded(&format!(
                "the provider did not complete the response within {d:?}"
            )),
            TransportError::Serialization(msg) => {
                CanonicalError::internal(format!("serialization error: {msg}")).create()
            }
            // A peer that does not conform to the wire framing is an internal
            // fault; naming the framing is what makes the detail actionable.
            TransportError::Framing { framing, source } => CanonicalError::internal(format!(
                "{} framing error: {source}",
                framing.media_type()
            ))
            .create(),
            TransportError::UrlBuild(msg) => {
                CanonicalError::internal(format!("URL build error: {msg}")).create()
            }
        }
    }
}

fn problem_to_canonical(problem: Problem, retry_after: Option<Duration>) -> CanonicalError {
    // Falls back to 500 if `try_from` fails on a Problem with no status at
    // all (only reachable from an SSE error event) - the safest guess when
    // nothing else is known.
    let status = problem.status.unwrap_or(500);
    let title = problem.title.clone();
    let detail = problem.detail.clone();
    match CanonicalError::try_from(problem) {
        Ok(err) => err,
        Err(_) => http_status_to_canonical(status, &format!("{title}: {detail}"), retry_after),
    }
}

fn synth_problem(category: ProblemCategory, detail: &str) -> Problem {
    Problem {
        problem_type: format!("gts://{}", category.gts_fragment()),
        title: category.title().to_owned(),
        status: Some(category.http_status()),
        detail: detail.to_owned(),
        instance: None,
        trace_id: None,
        // Carry every field any synthesizable category's context needs.
        // serde ignores unknown fields, so categories that don't use a given
        // key (e.g. NotFound ignores `reason`, PermissionDenied ignores the
        // resource fields) deserialize fine. `reason` is required by
        // `PermissionDeniedV1`; omitting it made `synth_to_canonical` panic for
        // 403 / gRPC PermissionDenied.
        context: serde_json::json!({
            "resource_type": "unknown",
            "resource_name": "unknown",
            "reason": detail,
        }),
        error_code: None,
        error_domain: None,
    }
}

#[allow(
    clippy::expect_used,
    reason = "synth_problem unconditionally constructs problem_type from ProblemCategory::canonical_type(), which is the canonical GTS URI registry — CanonicalError::try_from cannot fail for any input synth_problem can produce."
)]
fn synth_to_canonical(category: ProblemCategory, detail: &str) -> CanonicalError {
    CanonicalError::try_from(synth_problem(category, detail))
        .expect("synthetic problem_type is always a known canonical GTS URI")
}

/// Builds a category whose context is `context` from a synthetic `Problem`.
/// The resource fields are left out: a gateway status names no resource.
#[allow(
    clippy::expect_used,
    reason = "callers pass only DeadlineExceeded and ResourceExhausted with a context of their own V1 shape, so CanonicalError::try_from cannot fail."
)]
fn synth_with_context(
    category: ProblemCategory,
    detail: &str,
    context: serde_json::Value,
) -> CanonicalError {
    CanonicalError::try_from(Problem {
        problem_type: format!("gts://{}", category.gts_fragment()),
        title: category.title().to_owned(),
        status: Some(category.http_status()),
        detail: detail.to_owned(),
        instance: None,
        trace_id: None,
        context,
        error_code: None,
        error_domain: None,
    })
    .expect("synthetic problem has a known type and a context of its category's shape")
}

/// `DeadlineExceeded` with a fixed, caller-safe `detail` and no reason.
fn deadline_exceeded(detail: &str) -> CanonicalError {
    synth_with_context(
        ProblemCategory::DeadlineExceeded,
        detail,
        serde_json::json!({}),
    )
}

/// `ResourceExhausted` for an HTTP 429 from a peer that does not speak the
/// canonical envelope. One quota violation stands for the peer's unnamed
/// limit; it carries the `Retry-After` hint when the response had one, so a
/// caller can tell throttling with a known window from hard exhaustion.
fn throttled(retry_after: Option<Duration>) -> CanonicalError {
    let mut violation = serde_json::json!({
        "subject": "provider",
        "description": "the provider is throttling requests",
    });
    if let Some(retry_after) = retry_after {
        // Whole seconds, at least one, as for an open circuit: `Retry-After: 0`
        // still says the peer is throttling.
        violation["retry_after_seconds"] = retry_after.as_secs().max(1).into();
    }
    synth_with_context(
        ProblemCategory::ResourceExhausted,
        "the provider is throttling requests",
        serde_json::json!({ "violations": [violation] }),
    )
}

fn http_status_to_canonical(
    status: u16,
    body: &str,
    retry_after: Option<Duration>,
) -> CanonicalError {
    // `body` is peer-controlled (arbitrary UTF-8); a raw `&body[..200]` byte
    // slice panics if 200 lands inside a multi-byte character. Floor to the
    // nearest char boundary at or below 200.
    let preview: &str = if body.len() > 200 {
        let cut = (0..=200)
            .rev()
            .find(|&i| body.is_char_boundary(i))
            .unwrap_or(0);
        &body[..cut]
    } else {
        body
    };
    match status {
        401 => CanonicalError::unauthenticated()
            .with_reason(preview.to_owned())
            .create(),
        403 => synth_to_canonical(ProblemCategory::PermissionDenied, preview),
        404 => synth_to_canonical(ProblemCategory::NotFound, preview),
        409 => synth_to_canonical(ProblemCategory::AlreadyExists, preview),
        // The peer's body is dropped for both: the detail of these categories
        // reaches the caller, and a gateway's text is not for them.
        429 => throttled(retry_after),
        503 => CanonicalError::service_unavailable().create(),
        504 => deadline_exceeded("the provider gave no answer in time (HTTP 504)"),
        s => CanonicalError::internal(format!("HTTP {s}: {preview}")).create(),
    }
}

#[cfg(feature = "grpc-client")]
fn grpc_code_to_canonical(code: tonic::Code, message: String) -> CanonicalError {
    use tonic::Code;
    match code {
        Code::Unauthenticated => CanonicalError::unauthenticated()
            .with_reason(message)
            .create(),
        Code::Unavailable => CanonicalError::service_unavailable().create(),
        Code::NotFound => synth_to_canonical(ProblemCategory::NotFound, &message),
        Code::AlreadyExists => synth_to_canonical(ProblemCategory::AlreadyExists, &message),
        Code::PermissionDenied => synth_to_canonical(ProblemCategory::PermissionDenied, &message),
        // The provider does not serve this RPC. Within one major version that
        // means it runs an older minor release that predates the method.
        Code::Unimplemented => synth_to_canonical(
            ProblemCategory::Unimplemented,
            &format!(
                "provider does not implement this RPC; it may run an older minor version \
                 of the contract ({message})"
            ),
        ),
        other => CanonicalError::internal(format!("gRPC {other:?}: {message}")).create(),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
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

    // The gateway categories are built from synthetic contexts; a context-shape
    // regression must fail here, not panic in a caller. The REST path to these
    // is covered end to end in `tests/rest_error_canonical.rs`.
    #[test]
    fn http_429_is_resource_exhausted_with_or_without_a_hint() {
        for (retry_after, hint) in [
            (Some(std::time::Duration::from_secs(7)), Some(7)),
            (Some(std::time::Duration::ZERO), Some(1)),
            (None, None),
        ] {
            let err: CanonicalError = TransportError::HttpStatus {
                status: 429,
                body: "upstream text".into(),
                retry_after,
            }
            .into();
            assert!(matches!(err, CanonicalError::ResourceExhausted { .. }));
            assert_eq!(err.retry_after_seconds(), hint);
            assert!(!err.detail().contains("upstream"));
        }
    }

    #[test]
    fn http_504_and_client_timeout_are_deadline_exceeded() {
        for transport in [
            TransportError::HttpStatus {
                status: 504,
                body: "upstream text".into(),
                retry_after: None,
            },
            TransportError::Timeout(std::time::Duration::from_secs(5)),
        ] {
            let err: CanonicalError = transport.into();
            let CanonicalError::DeadlineExceeded { ref ctx, .. } = err else {
                panic!("expected DeadlineExceeded, got {err:?}");
            };
            assert_eq!(ctx.reason, None, "the reason is left to #6495");
            assert!(!err.detail().contains("upstream"));
        }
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
}

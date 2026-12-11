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
//!   and `resource_name = "unknown"` via a synthetic `Problem`.
//! - [`TransportError::Grpc`]: resource-scoped codes (`NotFound`,
//!   `AlreadyExists`, `PermissionDenied`) likewise construct the matching
//!   variant with synthetic "unknown" resource info.
//! - Other categories (Internal, Unavailable, Unauthenticated, ...) map
//!   directly via the canonical category mapping.

use toolkit_canonical_errors::{CanonicalError, Problem, ProblemCategory, resource_error};

use crate::runtime::transport_error::TransportError;

/// GTS-typed error scope for a contract call whose transport deadline elapsed
/// before the provider answered (the caller's own deadline, not the provider's).
#[resource_error(gts_id!("cf.core.contract.transport.v1~"))]
struct TransportDeadlineError;

impl From<TransportError> for CanonicalError {
    fn from(err: TransportError) -> Self {
        match err {
            TransportError::Problem { problem, .. } => problem_to_canonical(*problem),
            TransportError::HttpStatus { status, body, .. } => {
                http_status_to_canonical(status, &body)
            }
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
            // The caller's transport deadline elapsed before the provider
            // answered: say what happened rather than report an internal fault.
            // Retry and breaker classification stay on `TransportError` itself.
            TransportError::Timeout(d) => TransportDeadlineError::deadline_exceeded(format!(
                "no response from the provider within the {d:?} transport deadline"
            ))
            .create(),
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

fn problem_to_canonical(problem: Problem) -> CanonicalError {
    // Falls back to 500 if `try_from` fails on a Problem with no status at
    // all (only reachable from an SSE error event) - the safest guess when
    // nothing else is known.
    let status = problem.status.unwrap_or(500);
    let title = problem.title.clone();
    let detail = problem.detail.clone();
    match CanonicalError::try_from(problem) {
        Ok(err) => err,
        Err(_) => http_status_to_canonical(status, &format!("{title}: {detail}")),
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

fn http_status_to_canonical(status: u16, body: &str) -> CanonicalError {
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
        // A gateway in front of the provider could not reach it (502) or
        // gave up waiting for it (504): the provider is unavailable, which a
        // caller may retry or ride out, not an internal fault. The caller's
        // own deadline is `TransportError::Timeout` (`DeadlineExceeded`).
        502 | 504 => CanonicalError::service_unavailable()
            .with_detail(format!("HTTP {status} from a gateway"))
            .create(),
        503 => CanonicalError::service_unavailable().create(),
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
#[path = "canonical_tests.rs"]
mod tests;

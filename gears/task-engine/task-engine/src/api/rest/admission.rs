//! Admission permits: how many requests one node works on at once.
//!
//! A request takes a permit before its handler runs and gives it back with
//! the response. When no permit comes free in time, the request is refused
//! with `429` and `Retry-After`: a fast, clear answer instead of a queue
//! that grows in front of the database.
//!
//! The body of a request is read before its permit is taken (DESIGN §3.9:
//! request parsing runs outside the permit). The caller sets the pace of
//! its body, so a permit held while the body arrives would let a few slow
//! uploads take every permit of the node. The body is read up to the
//! configured limit of a request body and no further; a larger one is
//! refused with `413`.
//!
//! The execution path (heartbeat, complete, fail, release, cancel, and the
//! other calls of a worker that holds a lease) has permits of its own on
//! top of the shared ones. A node that is full of creates, reads and claims
//! still takes heartbeats and completions, so the work it already admitted
//! ends and frees capacity instead of timing out.
//!
//! A long-poll claim takes no permit here: it holds no database
//! connection while it waits. The claim service takes a shared permit for
//! each of its short looks at the database instead
//! ([`Gate`](crate::domain::gate::Gate)), so claims count against the
//! same limit as every other request.
//!
//! One subject may hold only a part of the shared permits
//! (`max_inflight_per_subject`): a caller that fills its share is refused
//! with `429`, and the others are not. The execution path has no such
//! share: a heartbeat or a completion that is refused costs a lease, and
//! what a subject can send there is bound by the tasks it holds.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use toolkit_canonical_errors::CanonicalError;

use crate::config::AdmissionConfig;
use crate::domain::error::DomainError;
use crate::domain::gate::{Gate, Share, Shares};

/// The largest request body read when the configuration names no limit:
/// the default of `max_request_body_bytes`.
const DEFAULT_BODY_LIMIT: usize = 1_048_576;

/// The class of a request: which permits it may take and how early it is
/// refused under load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// A worker that holds a lease, or a cancel: refused last.
    Execution,
    /// Creates, reads and operator calls.
    Shared,
    /// A long-poll claim: no permit.
    Exempt,
}

impl Class {
    /// The class of a request, from its method and path.
    #[must_use]
    pub fn of(method: &http::Method, path: &str) -> Self {
        // Queue routes are operator calls, whatever their last word is.
        if method != http::Method::POST || path.contains("/queues/") {
            return Self::Shared;
        }
        let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        match last {
            "claim" => Self::Exempt,
            // `entries` is here because only a lease holder writes entries.
            "heartbeat" | "start" | "progress" | "complete" | "fail" | "release" | "cancel"
            | "wait-conditions" | "entries" => Self::Execution,
            _ => Self::Shared,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Execution => "execution",
            Self::Shared => "shared",
            Self::Exempt => "exempt",
        }
    }
}

/// The permits of one node.
#[derive(Debug)]
pub struct Admission {
    shared: Arc<Gate>,
    reserved: Arc<Semaphore>,
    /// The permits each subject holds.
    by_subject: Arc<Shares>,
    retry_after_secs: u32,
    /// The largest request body, in bytes.
    body_limit: usize,
    /// The body size from which a warning is logged, in bytes.
    body_warn: usize,
}

impl Admission {
    /// Permits as the configuration sets them.
    #[must_use]
    pub fn new(config: &AdmissionConfig) -> Self {
        Self::sharing(config, Arc::new(Gate::new(config)))
    }

    /// Permits as the configuration sets them, with the shared ones taken
    /// from `gate`: the claim service draws on the same gate.
    #[must_use]
    pub fn sharing(config: &AdmissionConfig, gate: Arc<Gate>) -> Self {
        let permits = |count: u32| usize::try_from(count).unwrap_or(Semaphore::MAX_PERMITS);
        Self {
            shared: gate,
            reserved: Arc::new(Semaphore::new(permits(config.execution_reserved_permits))),
            by_subject: Shares::new(config.max_inflight_per_subject),
            retry_after_secs: config.retry_after_secs,
            body_limit: DEFAULT_BODY_LIMIT,
            body_warn: usize::MAX,
        }
    }

    /// The same permits with the body sizes of the configuration: bodies
    /// above `limit` bytes are refused, bodies above `warn` bytes are logged.
    #[must_use]
    pub fn with_body_sizes(mut self, limit: usize, warn: usize) -> Self {
        self.body_limit = limit;
        self.body_warn = warn;
        self
    }

    /// Reads the body of a request into memory, so that nothing after this
    /// waits for the caller.
    ///
    /// # Errors
    ///
    /// [`DomainError::BodyTooLarge`] for a body above the limit;
    /// [`DomainError::Invalid`] when the body cannot be read to its end.
    pub async fn read_body(&self, request: Request) -> Result<Request, DomainError> {
        let limit = self.body_limit;
        let (parts, body) = request.into_parts();
        // A declared length above the limit is refused without reading.
        let declared = parts
            .headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        if declared.is_some_and(|declared| declared > u64::try_from(limit).unwrap_or(u64::MAX)) {
            return Err(DomainError::BodyTooLarge { limit });
        }
        let bytes = match axum::body::to_bytes(body, limit).await {
            Ok(bytes) => bytes,
            Err(error) => {
                let too_large = std::error::Error::source(&error)
                    .is_some_and(<dyn std::error::Error>::is::<http_body_util::LengthLimitError>);
                if too_large {
                    return Err(DomainError::BodyTooLarge { limit });
                }
                tracing::debug!(%error, "a request body could not be read");
                return Err(DomainError::invalid("body", "could not be read to its end"));
            }
        };
        if bytes.len() > self.body_warn {
            tracing::warn!(
                path = %parts.uri.path(),
                size = bytes.len(),
                limit,
                "a large request body"
            );
        }
        Ok(Request::from_parts(parts, Body::from(bytes)))
    }

    /// Takes a permit for a request of `class`; `None` for a class that
    /// needs none.
    ///
    /// # Errors
    ///
    /// [`DomainError::Overloaded`] when no permit came free in time.
    pub async fn enter(&self, class: Class) -> Result<Option<OwnedSemaphorePermit>, DomainError> {
        if class == Class::Exempt {
            return Ok(None);
        }
        if class == Class::Execution
            && let Ok(permit) = Arc::clone(&self.reserved).try_acquire_owned()
        {
            return Ok(Some(permit));
        }
        match self.shared.enter().await {
            Ok(permit) => Ok(Some(permit)),
            Err(error) => {
                crate::telemetry::shed(class.name());
                Err(error)
            }
        }
    }

    /// Takes one place of the share of `subject`, for a request of the
    /// shared class; `None` for the other classes. The execution path is
    /// left out, so a subject that fills its share with creates and reads
    /// still keeps its leases alive.
    ///
    /// # Errors
    ///
    /// [`DomainError::Overloaded`] when the subject already holds its
    /// whole share. Only this caller is refused.
    pub fn share(&self, class: Class, subject: uuid::Uuid) -> Result<Option<Share>, DomainError> {
        if class != Class::Shared {
            return Ok(None);
        }
        if let Some(share) = self.by_subject.take(subject) {
            return Ok(Some(share));
        }
        crate::telemetry::shed("subject");
        Err(DomainError::Overloaded {
            retry_after_secs: self.retry_after_secs,
        })
    }
}

/// The middleware: the body is read, then one permit is held around the
/// handler.
pub async fn admit(admission: Arc<Admission>, request: Request, next: Next) -> Response {
    let class = Class::of(request.method(), request.uri().path());
    // Before the permit, and for every class: a claim takes no permit, but
    // its body has the same limit.
    let request = match admission.read_body(request).await {
        Ok(request) => request,
        Err(error) => return CanonicalError::from(error).into_response(),
    };
    // The caller is known here: the host authenticated the request before
    // the routes of the gear. A request without a caller is refused by its
    // handler, and holds no share until then.
    let subject = request
        .extensions()
        .get::<toolkit_security::SecurityContext>()
        .map(toolkit_security::SecurityContext::subject_id);
    let share = match subject.map(|subject| admission.share(class, subject)) {
        Some(Ok(share)) => share,
        Some(Err(error)) => return CanonicalError::from(error).into_response(),
        None => None,
    };
    match admission.enter(class).await {
        Ok(permit) => {
            let response = next.run(request).await;
            drop(permit);
            drop(share);
            response
        }
        Err(error) => CanonicalError::from(error).into_response(),
    }
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod admission_tests;

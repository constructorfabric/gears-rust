//! One exchange with the engine: the credential, the deadline and the
//! retry rule.

use std::time::Duration;

use secrecy::ExposeSecret as _;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::client::{build_default_http_client, map_send_error};
use toolkit_contract::runtime::config::{ClientConfig, RetryConfig};
use toolkit_contract::runtime::http::{map_http_error, parse_retry_after};
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_http::{HttpClient, HttpError, RequestBuilder};
use toolkit_security::SecurityContext;

use crate::CLAIM_WAIT_MAX;
use crate::error::Reason;

/// What a call may do again after a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Again {
    /// Sending the request twice has the effect of sending it once.
    Safe,
    /// The request may be sent again only when the answer says that the
    /// engine did nothing: `429`, or `503` as a problem document, a shed
    /// request. A claim is of
    /// this kind: when the answer is lost, the tasks it took would wait
    /// for the lease to end. `502` and `504` do not say that. They come
    /// from a gateway that got no answer in time, and the engine may have
    /// done the work.
    OnlyWhenRefused,
}

/// A success: its status and its body.
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) body: Vec<u8>,
}

/// What the timer of a call leaves to the timeout of the HTTP client. That
/// one fires first, so the circuit breaker counts a call the engine did not
/// answer; a call the outer timer drops, it does not see.
const TIMEOUT_GRACE: Duration = Duration::from_millis(50);

/// The HTTP clients and the configuration of one REST client.
pub(super) struct Transport {
    http: HttpClient,
    /// For the calls the engine may hold open (a claim that waits for a
    /// task). The HTTP client has a timeout of its own, and it is set when
    /// the client is built. So such a call needs a client with a longer
    /// one: with the client of the other calls it would end at their
    /// timeout, whatever deadline the call itself was given.
    http_long: HttpClient,
    config: ClientConfig,
    base_path: &'static str,
}

impl Transport {
    pub(super) fn new(base_path: &'static str, config: ClientConfig) -> Result<Self, HttpError> {
        let http = build_default_http_client("TaskEngineApi", &config)?;
        let mut long = config.clone();
        long.timeout = config.timeout.saturating_add(CLAIM_WAIT_MAX);
        let http_long = build_default_http_client("TaskEngineApi", &long)?;
        Ok(Self {
            http,
            http_long,
            config,
            base_path,
        })
    }

    pub(super) fn with_http_client(
        http: HttpClient,
        base_path: &'static str,
        config: ClientConfig,
    ) -> Self {
        Self {
            http: http.clone(),
            http_long: http,
            config,
            base_path,
        }
    }

    pub(super) fn url(&self, path: &str) -> String {
        format!(
            "{}{}{path}",
            self.config.base_url.trim_end_matches('/'),
            self.base_path
        )
    }

    /// The deadline of one attempt of a call that may wait `extra` on the
    /// engine's side.
    fn deadline(&self, extra: Duration) -> Duration {
        self.config
            .timeout
            .saturating_add(extra.min(CLAIM_WAIT_MAX))
    }

    /// One exchange under the retry rule. Every attempt is built afresh
    /// and carries the bearer of `ctx`.
    pub(super) async fn exchange(
        &self,
        ctx: &SecurityContext,
        again: Again,
        extra_wait: Duration,
        build: impl Fn(&HttpClient) -> Result<RequestBuilder, TransportError>,
    ) -> Result<Answer, CanonicalError> {
        let deadline = self.deadline(extra_wait);
        let http = if extra_wait.is_zero() {
            &self.http
        } else {
            &self.http_long
        };
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let error = match once(http, ctx, deadline, &build).await {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            if attempt >= self.config.retry.max_attempts.max(1) || !may_retry(&error, again) {
                return Err(error.into());
            }
            let delay = delay_before(&self.config.retry, attempt, &error);
            tracing::debug!(attempt, ?delay, %error, "task engine call is sent again");
            tokio::time::sleep(delay).await;
        }
    }
}

/// One attempt of a call, over `http`.
async fn once(
    http: &HttpClient,
    ctx: &SecurityContext,
    deadline: Duration,
    build: &impl Fn(&HttpClient) -> Result<RequestBuilder, TransportError>,
) -> Result<Answer, TransportError> {
    let mut request = build(http)?;
    if let Some(token) = ctx.bearer_token() {
        request = request.bearer_auth(token.expose_secret());
    }
    let attempt = async {
        let response = request.send().await.map_err(map_send_error)?;
        let status = response.status().as_u16();
        let retry_after = parse_retry_after(response.headers());
        let body = response.bytes().await.map_err(TransportError::network)?;
        if (200..300).contains(&status) {
            Ok(Answer {
                status,
                body: body.to_vec(),
            })
        } else {
            Err(map_http_error(
                status,
                String::from_utf8_lossy(&body).into_owned(),
                retry_after,
            ))
        }
    };
    tokio::time::timeout(deadline.saturating_add(TIMEOUT_GRACE), attempt)
        .await
        .map_err(|_| TransportError::Timeout(deadline))?
}

/// Whether the answer says that the request was refused before any work:
/// `429` (too many requests), or a `503` (the service takes none now)
/// that comes as a problem document.
///
/// Any other failure leaves open what the engine did. That holds for no
/// answer at all, and also for `502` and `504`: a gateway sends them when
/// the engine did not answer it in time, and the engine may still have
/// taken the request and done it. A `503` with no problem document is of
/// that kind too: the engine and the gateway of the platform always send
/// the document, so a plain one comes from a proxy in between, which also
/// answers so when the engine dropped the connection half way.
///
/// One case stays open. The engine itself answers `503` when it lost the
/// database while a write was committed, and such a write may be stored.
fn refused(error: &TransportError) -> bool {
    match error {
        TransportError::Problem { problem, .. } => matches!(problem.status, Some(429 | 503)),
        TransportError::HttpStatus { status, .. } => *status == 429,
        _ => false,
    }
}

/// The retry rule.
///
/// A call is sent again only after a failure that may pass: the network,
/// a timeout, or an engine that sheds load. An answer that ends the lease
/// (`LEASE_LOST`, `CLAIM_REVOKED`) is never retried: the task belongs to
/// someone else now, and the worker must stop.
pub(super) fn may_retry(error: &TransportError, again: Again) -> bool {
    if let TransportError::Problem { problem, .. } = error
        && let Ok(canonical) = CanonicalError::try_from((**problem).clone())
        && Reason::of(&canonical).is_some_and(Reason::ends_lease)
    {
        return false;
    }
    if !error.is_transient() {
        return false;
    }
    match again {
        Again::Safe => true,
        Again::OnlyWhenRefused => refused(error),
    }
}

/// The wait before the next attempt: what the engine advised, or a delay
/// that doubles with every attempt.
fn delay_before(retry: &RetryConfig, attempt: u32, error: &TransportError) -> Duration {
    if let Some(advised) = error.retry_after() {
        return advised.min(retry.max_delay);
    }
    let doubled = retry
        .base_delay
        .saturating_mul(2_u32.saturating_pow(attempt.saturating_sub(1)));
    doubled.min(retry.max_delay)
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod transport_tests;

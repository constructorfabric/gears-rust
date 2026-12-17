use std::sync::Arc;
use std::time::{Duration, Instant};

use toolkit_security::AccessScope;
use toolkit_utils::SecretString;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone as _, Utc};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

use crate::domain::error::DomainError;
use crate::domain::ports::github::{FetchOptions, RateLimitQuota, SHARED_CACHE_PARTITION};
use crate::domain::sync::telemetry::{GithubApi, RequestOutcome, SessionTelemetry, TelemetryEntry};
use crate::infra::github::cache::{CacheKey, CachedResponse, HttpCache, NoCache};
use crate::infra::github::compression::MAX_BODY_BYTES;
use crate::infra::github::metrics::{GithubRequestMetrics, Outcome};
use crate::infra::github::pagination::parse_link_next;
use crate::infra::github::rate_limit::{
    AuthoritativeQuota, QuotaProbe, RateLimitController, RateLimitHeaders,
};
use crate::redact::redacted_word;

/// Items asked for per request. GitHub's maximum, so a listing of a given
/// size costs the fewest requests.
const FIRST_PAGE_SIZE: u32 = 100;
const ACCEPT_JSON: &str = "application/vnd.github+json";

fn within_since(state: &str, updated_at: &str, since: Option<DateTime<Utc>>) -> bool {
    let Some(since) = since else {
        return true;
    };
    if state == "open" {
        return true;
    }
    DateTime::parse_from_rfc3339(updated_at).is_ok_and(|at| at.with_timezone(&Utc) >= since)
}

/// Whether `updated_at` is older than a bound this sweep was given. No
/// bound means nothing is too old.
fn older_than(updated_at: &str, bound: Option<DateTime<Utc>>) -> bool {
    bound.is_some_and(|bound| {
        DateTime::parse_from_rfc3339(updated_at).is_ok_and(|at| at.with_timezone(&Utc) < bound)
    })
}

fn updated_after_param(updated_after: Option<DateTime<Utc>>) -> String {
    updated_after.map_or_else(String::new, |at| {
        format!(
            "&since={}",
            at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )
    })
}

/// One fetched page: the decoded body, the `rel="next"` link if the listing
/// continues, and the response's `ETag`.
struct FetchedPage<T> {
    parsed: T,
    next_url: Option<String>,
    etag: Option<String>,
}

const USER_AGENT: &str = concat!("cf-gears-github-mirror/", env!("CARGO_PKG_VERSION"));

/// The REST API version every request pins (DESIGN 3.5). Without it the
/// response schema follows GitHub's default, which can change under us.
const GITHUB_API_VERSION: &str = "2022-11-28";
/// Times in a row GitHub may answer one request with a rate limit before the
/// task gives up. A limit is a wait, not an error, so this is generous: at
/// [`MAX_RETRY_SLEEP`] a request rides out a whole hourly window.
const RATE_LIMIT_RETRIES: u32 = 30;
const UPSTREAM_RETRIES: u32 = 3;
const UPSTREAM_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

fn graphql_url(api_base_url: &str) -> String {
    let base = api_base_url.trim_end_matches('/');
    if let Some(host) = base.strip_suffix("/api/v3") {
        return format!("{host}/api/graphql");
    }
    format!("{base}/graphql")
}

/// The error a refused GraphQL query ends on.
///
/// Only the count and GitHub's own `type` vocabulary (`NOT_FOUND`,
/// `RATE_LIMITED`, `FORBIDDEN` and the like) go into the message. The bodies
/// carry `message` and `path` text written by GitHub about the thing that was
/// refused, and the error text is stored on the session and served from the
/// API, where [`crate::redact::redacted`] is a filter for the mirror's own
/// sentences rather than for an upstream body. The whole answer is logged
/// instead, where that assumption holds.
fn graphql_refused(errors: &[serde_json::Value]) -> DomainError {
    let kinds: Vec<&str> = errors
        .iter()
        .map(|error| {
            error
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unspecified")
        })
        .collect();
    tracing::warn!(
        count = errors.len(),
        answer = ?errors,
        "GitHub refused a GraphQL query"
    );
    DomainError::internal(format!(
        "GitHub refused the GraphQL query: {} error(s), {}",
        errors.len(),
        kinds.join(", ")
    ))
}

enum ReadFailure {
    Transport(reqwest::Error),
    TooLarge,
}

impl ReadFailure {
    fn into_error(self) -> DomainError {
        match self {
            Self::Transport(e) => {
                DomainError::internal(format!("GitHub response read failed: {e}"))
            }
            Self::TooLarge => DomainError::internal(format!(
                "GitHub response is larger than {MAX_BODY_BYTES} bytes"
            )),
        }
    }
}

async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>, ReadFailure> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(ReadFailure::Transport)? {
        let size = body.len().saturating_add(chunk.len());
        if u64::try_from(size).unwrap_or(u64::MAX) > MAX_BODY_BYTES {
            return Err(ReadFailure::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
async fn read_capped(response: reqwest::Response) -> Result<Vec<u8>, DomainError> {
    read_body(response).await.map_err(ReadFailure::into_error)
}

fn graphql_rate_limited(body: &serde_json::Value) -> bool {
    body.get("data").is_none_or(serde_json::Value::is_null)
        && body
            .get("errors")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|errors| {
                errors.iter().any(|error| {
                    error.get("type").and_then(serde_json::Value::as_str) == Some("RATE_LIMITED")
                })
            })
}

/// Whether the URL points at this machine, where plain `http` carries no token
/// over a network. Mirrors the same check on the gear config, which catches a
/// bad deployment; this one catches a direct caller of the constructor.
fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost" || host.ends_with(".localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Requests in flight a client allows before the gear config says otherwise.
/// Matches the PRD's "parallelism <= 8" rate-limit threshold.
const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 8;
/// Longest exponential back-off sleep for a rate limit that carried no
/// guidance; limits with `Retry-After` or a reset stamp are waited out by the
/// token's controller instead.
const MAX_RETRY_SLEEP: std::time::Duration = std::time::Duration::from_mins(5);

/// Whether a `403` is GitHub's rate limiter rather than an authorization
/// refusal: rate-limit responses carry `Retry-After` or an exhausted
/// `x-ratelimit-remaining`.
fn is_rate_limited(seen: &RateLimitHeaders) -> bool {
    seen.retry_after_secs.is_some() || seen.remaining == Some(0)
}

/// The `outcome` a finished request is counted under.
fn outcome_of(status: reqwest::StatusCode) -> Outcome {
    if status == reqwest::StatusCode::NOT_MODIFIED {
        Outcome::NotModified
    } else if status.is_success() {
        Outcome::Fresh
    } else {
        Outcome::Failed
    }
}

/// Exponential wait for a rate limit that came with neither `Retry-After`
/// nor an exhausted budget, so the controller has nothing to park on; capped
/// at [`MAX_RETRY_SLEEP`].
fn fallback_delay(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1u64 << attempt.min(8)).min(MAX_RETRY_SLEEP)
}

/// Releases the token's in-flight slot when dropped, so an admitted request
/// counts against its controller exactly as long as it is in flight.
struct Admission<'a> {
    controller: &'a RateLimitController,
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.controller.release();
    }
}

/// The controller's authoritative-quota hook: `GET /rate_limit`, which GitHub
/// answers without charging the budget.
struct RateLimitProbe {
    http: reqwest::Client,
    url: String,
    token: Arc<Token>,
}

impl std::fmt::Debug for RateLimitProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimitProbe")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl QuotaProbe for RateLimitProbe {
    async fn fetch_core_quota(&self) -> Option<AuthoritativeQuota> {
        let mut request = self
            .http
            .get(&self.url)
            .header("Accept", ACCEPT_JSON)
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION);
        if let Some(token) = self.token.get() {
            request = request.bearer_auth(token.expose());
        }
        let body: serde_json::Value = request
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let core = body.get("resources")?.get("core")?;
        Some(AuthoritativeQuota {
            remaining: u32::try_from(core.get("remaining")?.as_u64()?).ok()?,
            limit: u32::try_from(core.get("limit")?.as_u64()?).ok()?,
            reset_at: core
                .get("reset")
                .and_then(serde_json::Value::as_i64)
                .and_then(|secs| Utc.timestamp_opt(secs, 0).single()),
        })
    }
}

fn retry_delay(headers: &reqwest::header::HeaderMap, attempt: u32) -> std::time::Duration {
    let seconds = header_string(headers, "retry-after")
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| {
            let reset = header_string(headers, "x-ratelimit-reset")?
                .parse::<i64>()
                .ok()?;
            u64::try_from(reset - Utc::now().timestamp()).ok()
        })
        .unwrap_or(1u64 << attempt.min(8));
    std::time::Duration::from_secs(seconds.max(1)).min(MAX_RETRY_SLEEP)
}

/// One response header as an owned string, when it is present and printable.
fn header_string(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned)
}
/// Time to establish the TCP/TLS connection to GitHub.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Time budget for one REST/GraphQL call. A sync makes ~115 of these, so an
/// unbounded client would let one hung request stall the whole sync — this is
/// independent of any edge-level (e.g. api-gateway) timeout the gear does not
/// control.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(1);

/// The `rel="next"` URL from a response's `Link` header, if it advertises one.
fn next_link(headers: &reqwest::header::HeaderMap) -> Option<String> {
    header_string(headers, "link")
        .as_deref()
        .and_then(parse_link_next)
}

impl GithubClient {
    fn cache_prefixes(&self, owner: &str, name: Option<&str>, repo_ids: &[i64]) -> Vec<String> {
        let base = self.api_base_url.trim_end_matches('/');
        let prefix = match name {
            Some(name) => format!("{base}/repos/{owner}/{name}"),
            None => format!("{base}/repos/{owner}"),
        };
        std::iter::once(prefix)
            .chain(
                repo_ids
                    .iter()
                    .map(|id| format!("{base}/repositories/{id}")),
            )
            .collect()
    }
}

fn cache_partition(options: &FetchOptions) -> (AccessScope, uuid::Uuid) {
    if options.public_repo.get() == Some(&true) {
        (
            AccessScope::for_tenant(SHARED_CACHE_PARTITION),
            SHARED_CACHE_PARTITION,
        )
    } else {
        (options.access_scope.clone(), options.tenant_id)
    }
}

struct Token(Option<SecretString>);

impl Token {
    fn get(&self) -> Option<&SecretString> {
        self.0.as_ref()
    }
}

fn refuse_cleartext(api_base_url: &str, parsed: &url::Url) -> Result<(), DomainError> {
    if parsed.scheme() == "http" && !is_loopback(parsed) {
        return Err(DomainError::internal(format!(
            "the GitHub API base URL {} uses http, which would send the token in cleartext; \
             use https, or a loopback host for local testing",
            redacted_word(api_base_url)
        )));
    }
    Ok(())
}

/// GitHub REST client for the mirror (gears-rust#4630).
///
/// Conditional requests, `Link`-header pagination and per-token rate-limit
/// admission (ADR-0003) are in. One client reads with one token: the gear's
/// own client with none, and one client per credential a sync names
/// (gears-rust#5970, see [`crate::infra::github::credentials`]).
pub struct GithubClient {
    http: reqwest::Client,
    api_base_url: String,
    api_origin: url::Origin,
    token: Arc<Token>,
    cache: Arc<dyn HttpCache>,
    /// Ceiling on requests in flight, shared by every sync using this client
    /// and by every client [`Self::with_shared_permits`] handed it to.
    /// GitHub's secondary rate limit reacts to concurrency, so the ceiling is
    /// global rather than per sync.
    permits: Arc<Semaphore>,
    /// The token's admission controller: every request is admitted here
    /// before it takes a shared permit, so a token that is backing off or out
    /// of budget never occupies capacity another token could use.
    controller: Arc<RateLimitController>,
    /// Ceiling the controller's adaptive soft cap may grow to.
    max_cap: u32,
    metrics: GithubRequestMetrics,
    upstream_backoff: std::time::Duration,
    max_retry_sleep: std::time::Duration,
}

impl GithubClient {
    /// # Errors
    /// Whatever [`Self::with_cache`] returns: this is that call with a cache
    /// that stores nothing.
    pub fn new(api_base_url: String, token: Option<SecretString>) -> Result<Self, DomainError> {
        Self::with_cache(api_base_url, token, Arc::new(NoCache))
    }

    /// A client that revalidates against `cache` instead of re-fetching.
    ///
    /// # Errors
    /// Returns `DomainError::Internal` when the underlying HTTP client cannot
    /// be constructed, when `api_base_url` does not parse, when it would carry
    /// the token over plain `http` to another machine, or when it has no host
    /// for a `next` link to be compared against.
    pub fn with_cache(
        api_base_url: String,
        token: Option<SecretString>,
        cache: Arc<dyn HttpCache>,
    ) -> Result<Self, DomainError> {
        let parsed = url::Url::parse(&api_base_url)
            .map_err(|e| DomainError::internal(format!("invalid GitHub API base URL: {e}")))?;
        let redirect_origin = parsed.origin();
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() < MAX_REDIRECTS
                    && attempt.url().origin() == redirect_origin
                {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .map_err(|e| DomainError::internal(format!("failed to build HTTP client: {e}")))?;
        if token.is_some() {
            refuse_cleartext(&api_base_url, &parsed)?;
        }
        let api_origin = parsed.origin();
        if matches!(api_origin, url::Origin::Opaque(_)) {
            return Err(DomainError::internal(format!(
                "the GitHub API base URL {} has no host to compare a next link against",
                redacted_word(&api_base_url)
            )));
        }
        let token = Arc::new(Token(token));
        let controller = Arc::new(RateLimitController::new());
        controller.set_quota_probe(Arc::new(RateLimitProbe {
            http: http.clone(),
            url: format!("{}/rate_limit", api_base_url.trim_end_matches('/')),
            token: Arc::clone(&token),
        }));
        Ok(Self {
            http,
            api_base_url,
            api_origin,
            token,
            cache,
            permits: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_REQUESTS)),
            controller,
            max_cap: u32::try_from(DEFAULT_MAX_CONCURRENT_REQUESTS).unwrap_or(u32::MAX),
            metrics: GithubRequestMetrics::from_global(),
            upstream_backoff: UPSTREAM_BACKOFF,
            max_retry_sleep: MAX_RETRY_SLEEP,
        })
    }

    #[must_use]
    pub fn with_upstream_backoff(mut self, base: std::time::Duration) -> Self {
        self.upstream_backoff = base;
        self
    }

    #[must_use]
    pub fn with_max_retry_sleep(mut self, longest: std::time::Duration) -> Self {
        self.max_retry_sleep = longest;
        self
    }

    /// Cap the requests this client keeps in flight at `max`.
    #[must_use]
    pub fn with_max_concurrent_requests(self, max: std::num::NonZeroUsize) -> Self {
        self.with_shared_permits(Arc::new(Semaphore::new(max.get())), max)
    }

    /// Take request permits from `permits`, which holds `max` of them and
    /// may be shared with other clients, so the ceiling on requests in
    /// flight stays one across every token the gear reads with.
    #[must_use]
    pub fn with_shared_permits(
        mut self,
        permits: Arc<Semaphore>,
        max: std::num::NonZeroUsize,
    ) -> Self {
        self.permits = permits;
        self.max_cap = u32::try_from(max.get()).unwrap_or(u32::MAX);
        self
    }

    /// Admission for one outbound request: the token's controller first, then
    /// a shared permit, both held until the response body has been read. A
    /// backoff another request set while this one waited for its permit sends
    /// it back to the controller, so it does not go out inside that backoff. A
    /// cancelled run gives up the wait instead of holding the shutdown.
    async fn admit(
        &self,
        telemetry: &SessionTelemetry,
        cancel: &CancellationToken,
    ) -> Result<(Admission<'_>, SemaphorePermit<'_>), DomainError> {
        loop {
            let asked = Instant::now();
            tokio::select! {
                admitted = self.controller.admit() => {
                    let parked = admitted
                        .map_err(|e| DomainError::internal(format!("GitHub rate limit: {e}")))?;
                    if parked {
                        telemetry.add_rate_limit_wait(asked.elapsed());
                    }
                }
                () = cancel.cancelled() => return Err(DomainError::Cancelled),
            }
            let admission = Admission {
                controller: &self.controller,
            };
            let permit = tokio::select! {
                permit = self.permits.acquire() => permit
                    .map_err(|e| DomainError::internal(format!("request semaphore closed: {e}")))?,
                () = cancel.cancelled() => return Err(DomainError::Cancelled),
            };
            if !self.controller.backing_off().await {
                return Ok((admission, permit));
            }
        }
    }

    /// Send `request`, timing it, and give up as soon as the run is cancelled.
    /// The inner result is the transport's own, so a caller can still retry a
    /// network failure; a request that gets no answer at all is counted as
    /// failed with status 0.
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        sent: &Sent<'_>,
        telemetry: &SessionTelemetry,
        cancel: &CancellationToken,
    ) -> Result<(reqwest::Result<reqwest::Response>, Duration), DomainError> {
        let started = Instant::now();
        let outcome = tokio::select! {
            outcome = request.send() => outcome,
            () = cancel.cancelled() => return Err(DomainError::Cancelled),
        };
        let took = started.elapsed();
        if outcome.is_ok() {
            self.controller.record_answer_time(took).await;
        } else {
            self.count(
                telemetry,
                sent,
                0,
                Outcome::Failed,
                took,
                &RateLimitHeaders::default(),
            );
        }
        Ok((outcome, took))
    }

    fn count<'t>(
        &self,
        telemetry: &'t SessionTelemetry,
        sent: &Sent<'_>,
        status: u16,
        outcome: Outcome,
        took: Duration,
        seen: &RateLimitHeaders,
    ) -> PendingLine<'t> {
        self.metrics
            .request(http_method(sent.api), status, outcome, took, seen);
        telemetry.count_request(sent.api, request_outcome(outcome));
        PendingLine {
            telemetry,
            entry: TelemetryEntry {
                api: sent.api,
                method: http_method(sent.api),
                url: redacted_word(sent.url),
                status,
                outcome: request_outcome(outcome),
                duration_ms: u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
                rate_limit_remaining: seen.remaining,
                rate_limit_reset: seen.reset_at,
                cache_hit: outcome == Outcome::NotModified,
                etag_used: sent.etag_used,
                response_bytes: 0,
                graphql_points: None,
                requested_at: Utc::now()
                    - chrono::Duration::from_std(took).unwrap_or_else(|_| chrono::Duration::zero()),
            },
        }
    }

    /// Feed a response's rate-limit headers to the token's controller.
    async fn observe(
        &self,
        headers: &reqwest::header::HeaderMap,
        status: reqwest::StatusCode,
    ) -> RateLimitHeaders {
        let mut seen = RateLimitHeaders::parse(
            headers
                .iter()
                .filter_map(|(name, value)| value.to_str().ok().map(|v| (name.as_str(), v))),
        );
        seen.is_secondary_rate_limit = status == reqwest::StatusCode::TOO_MANY_REQUESTS;
        self.controller
            .observe(&seen, status.as_u16(), self.max_cap)
            .await;
        seen
    }

    /// Sleep before retrying a limit that gave the controller nothing to park
    /// on: no `Retry-After` and a budget that is not exhausted.
    async fn wait_without_guidance(
        &self,
        seen: &RateLimitHeaders,
        attempt: u32,
        telemetry: &SessionTelemetry,
        cancel: &CancellationToken,
    ) -> Result<(), DomainError> {
        if seen.retry_after_secs.is_none() && seen.remaining.is_none_or(|left| left > 0) {
            self.pause(fallback_delay(attempt), telemetry, cancel)
                .await?;
        }
        Ok(())
    }

    async fn pause(
        &self,
        delay: std::time::Duration,
        telemetry: &SessionTelemetry,
        cancel: &CancellationToken,
    ) -> Result<(), DomainError> {
        let delay = delay.min(self.max_retry_sleep);
        tokio::select! {
            () = tokio::time::sleep(delay) => telemetry.add_rate_limit_wait(delay),
            () = cancel.cancelled() => return Err(DomainError::Cancelled),
        }
        Ok(())
    }

    /// The stored entry for this request, unless `force` says to ignore it.
    ///
    /// A cache read that fails is a warning, not an error: the worst case is a
    /// full fetch, which is what would have happened anyway.
    async fn cached_entry(
        &self,
        options: &FetchOptions,
        url: &str,
        key: &CacheKey,
    ) -> Option<CachedResponse> {
        if options.force.skips_cache() {
            return None;
        }
        let (scope, tenant_id) = cache_partition(options);
        match self.cache.get(&scope, tenant_id, key).await {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!(url = %redacted_word(url), error = %e, "cache read failed; fetching fresh");
                None
            }
        }
    }

    /// The GET request, carrying auth and whichever validator the entry holds.
    fn conditional_request(
        &self,
        url: &str,
        cached: Option<&CachedResponse>,
        token: Option<&SecretString>,
    ) -> reqwest::RequestBuilder {
        let mut request = self
            .http
            .get(url)
            .header("Accept", ACCEPT_JSON)
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION);
        if let Some(token) = token {
            request = request.bearer_auth(token.expose());
        }
        match cached {
            Some(CachedResponse {
                etag: Some(etag), ..
            }) => request.header("If-None-Match", etag.clone()),
            Some(CachedResponse {
                last_modified: Some(modified),
                ..
            }) => request.header("If-Modified-Since", modified.clone()),
            _ => request,
        }
    }

    /// One response: what it parsed to, plus the `rel="next"` URL if the list
    /// continues.
    ///
    /// Every request is admitted by the token's controller before it takes a
    /// shared permit (ADR-0003). A rate limit (429, or a 403 carrying rate-limit
    /// headers) halves the token's soft cap and parks its requests for
    /// `Retry-After`; an exhausted budget is confirmed against `/rate_limit`
    /// and waited out until the reset. Only [`RATE_LIMIT_RETRIES`] refusals in
    /// a row fail the request.
    #[allow(
        clippy::cognitive_complexity,
        reason = "inflated by the tracing and tokio::select! macros; each branch is one retry rule"
    )]
    async fn get_page<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        options: &FetchOptions,
    ) -> Result<FetchedPage<T>, DomainError> {
        self.check_origin(url)?;
        let key = CacheKey::compute("GET", url, ACCEPT_JSON);
        let cached = self.cached_entry(options, url, &key).await;
        let token = self.token.get();
        let sent = Sent {
            api: GithubApi::Rest,
            url,
            etag_used: cached.as_ref().is_some_and(|c| c.etag.is_some()),
        };

        let mut attempt: u32 = 0;
        let mut upstream_attempt: u32 = 0;
        // `_admission` and `_permit` live until this function returns, so a
        // request counts against both ceilings until its body has been read.
        // A retry gives them up first: a request asleep on a backoff is not
        // in flight.
        let (body, etag, last_modified, next_page, _admission, _permit, mut line) = loop {
            let (admission, permit) = self.admit(&options.telemetry, &options.cancel).await?;
            let (outcome, took) = self
                .send(
                    self.conditional_request(url, cached.as_ref(), token),
                    &sent,
                    &options.telemetry,
                    &options.cancel,
                )
                .await?;
            let response = match outcome {
                Ok(response) => response,
                Err(e) if upstream_attempt < UPSTREAM_RETRIES => {
                    drop(permit);
                    drop(admission);
                    self.back_off_upstream(url, &e.to_string(), upstream_attempt, &options.cancel)
                        .await?;
                    upstream_attempt += 1;
                    continue;
                }
                Err(e) => {
                    return Err(DomainError::internal(format!("GitHub request failed: {e}")));
                }
            };

            let status = response.status();
            let seen = self.observe(response.headers(), status).await;
            if status.is_server_error() && upstream_attempt < UPSTREAM_RETRIES {
                self.count(
                    &options.telemetry,
                    &sent,
                    status.as_u16(),
                    Outcome::Failed,
                    took,
                    &seen,
                );
                drop(permit);
                drop(admission);
                self.back_off_upstream(url, &status.to_string(), upstream_attempt, &options.cancel)
                    .await?;
                upstream_attempt += 1;
                continue;
            }
            let rate_limited = status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || (status == reqwest::StatusCode::FORBIDDEN && is_rate_limited(&seen));
            if rate_limited && attempt < RATE_LIMIT_RETRIES {
                self.count(
                    &options.telemetry,
                    &sent,
                    status.as_u16(),
                    Outcome::RateLimited,
                    took,
                    &seen,
                );
                tracing::warn!(
                    url = %redacted_word(url),
                    %status,
                    attempt,
                    retry_after_secs = ?seen.retry_after_secs,
                    remaining = ?seen.remaining,
                    "GitHub rate limit hit; backing off before retrying"
                );
                drop(permit);
                drop(admission);
                self.wait_without_guidance(&seen, attempt, &options.telemetry, &options.cancel)
                    .await?;
                attempt += 1;
                continue;
            }
            let line = self.count(
                &options.telemetry,
                &sent,
                status.as_u16(),
                outcome_of(status),
                took,
                &seen,
            );

            if status == reqwest::StatusCode::NOT_MODIFIED {
                return Self::serve_from_cache(
                    url,
                    cached.as_ref(),
                    response.headers(),
                    &options.telemetry,
                );
            }
            if let Some(refusal) = unusable_answer(status, rate_limited, url) {
                return Err(refusal);
            }

            let etag = header_string(response.headers(), "etag");
            let last_modified = header_string(response.headers(), "last-modified");
            let next_page = next_link(response.headers());
            match read_body(response).await {
                Ok(body) => {
                    break (
                        body,
                        etag,
                        last_modified,
                        next_page,
                        admission,
                        permit,
                        line,
                    );
                }
                Err(ReadFailure::Transport(e)) if upstream_attempt < UPSTREAM_RETRIES => {
                    drop(permit);
                    drop(admission);
                    self.back_off_upstream(url, &e.to_string(), upstream_attempt, &options.cancel)
                        .await?;
                    upstream_attempt += 1;
                }
                Err(failure) => return Err(failure.into_error()),
            }
        };

        let entry = CachedResponse {
            body: String::from_utf8(body)
                .map_err(|e| DomainError::internal(format!("GitHub response read failed: {e}")))?,
            etag,
            last_modified,
            next_page,
        };
        self.metrics.response_bytes("GET", entry.body.len());
        options.telemetry.add_downloaded(entry.body.len());
        line.entry.response_bytes = u64::try_from(entry.body.len()).unwrap_or(u64::MAX);

        let parsed = serde_json::from_str(&entry.body)
            .map_err(|e| DomainError::internal(format!("GitHub response decode failed: {e}")))?;
        let next_url = entry.next_page.clone();
        let etag = entry.etag.clone();
        self.remember(options, url, &key, entry).await;
        Ok(FetchedPage {
            parsed,
            next_url,
            etag,
        })
    }

    /// Serve a `304` from the stored entry.
    ///
    /// The `Link` header on the `304` wins when GitHub sends one; otherwise the
    /// entry's stored `next` is used, because losing it would silently truncate
    /// the listing to the pages already walked.
    fn serve_from_cache<T: serde::de::DeserializeOwned>(
        url: &str,
        cached: Option<&CachedResponse>,
        headers: &reqwest::header::HeaderMap,
        telemetry: &SessionTelemetry,
    ) -> Result<FetchedPage<T>, DomainError> {
        let entry = cached.ok_or_else(|| {
            DomainError::internal(format!("GitHub answered 304 for {url} with nothing cached"))
        })?;
        telemetry.add_saved(entry.body.len());
        tracing::debug!(url = %redacted_word(url), "304 Not Modified - served from cache, no quota spent");

        let parsed = serde_json::from_str(&entry.body).map_err(|e| {
            DomainError::internal(format!(
                "cached GitHub body for {url} no longer parses: {e}"
            ))
        })?;
        let next_url = next_link(headers).or_else(|| entry.next_page.clone());
        let etag = header_string(headers, "etag").or_else(|| entry.etag.clone());
        Ok(FetchedPage {
            parsed,
            next_url,
            etag,
        })
    }

    /// GET `path`, revalidating against the cache when possible.
    ///
    /// A stored `ETag` is replayed as `If-None-Match`; GitHub answers `304`
    /// without charging a rate-limit unit and the cached body is returned.
    /// `options.force` skips the validator so the response is always fresh.
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        options: &FetchOptions,
    ) -> Result<T, DomainError> {
        let url = format!("{}{path}", self.api_base_url.trim_end_matches('/'));
        let fetched = self.get_page(&url, options).await?;
        Ok(fetched.parsed)
    }

    fn absolute(&self, path: &str) -> String {
        format!("{}{path}", self.api_base_url.trim_end_matches('/'))
    }

    async fn back_off_upstream(
        &self,
        url: &str,
        reason: &str,
        attempt: u32,
        cancel: &CancellationToken,
    ) -> Result<(), DomainError> {
        let delay = self.upstream_backoff.saturating_mul(1u32 << attempt.min(8));
        tracing::warn!(
            url = %redacted_word(url),
            reason,
            attempt,
            delay_secs = delay.as_secs(),
            "GitHub did not answer properly; retrying"
        );
        tokio::select! {
            () = tokio::time::sleep(delay) => Ok(()),
            () = cancel.cancelled() => Err(DomainError::Cancelled),
        }
    }

    fn check_origin(&self, url: &str) -> Result<(), DomainError> {
        let target = url::Url::parse(url).map_err(|e| {
            DomainError::internal(format!("GitHub handed back an unusable URL: {e}"))
        })?;
        if target.origin() == self.api_origin {
            return Ok(());
        }
        Err(DomainError::internal(format!(
            "refusing to follow a link off {}: {}",
            redacted_word(&self.api_base_url),
            redacted_word(url)
        )))
    }

    /// GET `path` and every page after it, concatenated, plus whether the
    /// listing was walked to its end.
    ///
    /// Follows the `Link` header's `rel="next"` until it stops appearing.
    /// Without this a listing is silently truncated to whatever fits in one
    /// page, which is the single most misleading way a mirror can be wrong.
    /// The completeness flag is what lets a sync reconcile deletions: rows may
    /// only be removed for a listing that ran out of pages. Only the small
    /// families come through here; issues, pull requests and commits stream
    /// one page per port call instead, so a large repository is never held
    /// whole.
    async fn get_json_all<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        options: &FetchOptions,
    ) -> Result<(Vec<T>, bool), DomainError> {
        let mut url = self.absolute(path);
        let mut items: Vec<T> = Vec::new();
        loop {
            let fetched: FetchedPage<Vec<T>> = self.get_page(&url, options).await?;
            let mut batch = fetched.parsed;
            items.append(&mut batch);
            match fetched.next_url {
                Some(next) => url = next,
                None => return Ok((items, true)),
            }
        }
    }

    async fn get_json_newest_wrapped<P: serde::de::DeserializeOwned, T>(
        &self,
        path: &str,
        options: &FetchOptions,
        max_pages: usize,
        unwrap: impl Fn(P) -> Vec<T>,
    ) -> Result<Vec<T>, DomainError> {
        let mut url = self.absolute(path);
        let mut items: Vec<T> = Vec::new();
        for _ in 0..max_pages {
            let fetched: FetchedPage<P> = self.get_page(&url, options).await?;
            items.extend(unwrap(fetched.parsed));
            match fetched.next_url {
                Some(next) => url = next,
                None => return Ok(items),
            }
        }
        tracing::debug!(
            path = %redacted_word(path),
            max_pages,
            "stopped after the newest pages; older entries keep what was stored"
        );
        Ok(items)
    }

    async fn get_json_all_wrapped<P: serde::de::DeserializeOwned, T>(
        &self,
        path: &str,
        options: &FetchOptions,
        unwrap: impl Fn(P) -> Vec<T>,
    ) -> Result<Vec<T>, DomainError> {
        let mut url = self.absolute(path);
        let mut items: Vec<T> = Vec::new();
        loop {
            let fetched: FetchedPage<P> = self.get_page(&url, options).await?;
            items.extend(unwrap(fetched.parsed));
            match fetched.next_url {
                Some(next) => url = next,
                None => return Ok(items),
            }
        }
    }

    /// Store a fresh response so the next request can revalidate it.
    ///
    /// Entries without a validator are dropped: the next request could not
    /// revalidate them and would re-fetch anyway, so keeping the body only
    /// costs storage. A failed write is a warning for the same reason.
    async fn remember(
        &self,
        options: &FetchOptions,
        url: &str,
        key: &CacheKey,
        entry: CachedResponse,
    ) {
        if !entry.is_revalidatable() {
            return;
        }
        let (scope, tenant_id) = cache_partition(options);
        if let Err(e) = self.cache.put(&scope, tenant_id, key, url, entry).await {
            tracing::warn!(url = %redacted_word(url), error = %e, "cache write failed; the next sync will re-fetch");
        }
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "inflated by the tracing and tokio::select! macros; each branch is one retry rule"
    )]
    async fn post_graphql(
        &self,
        query: &str,
        variables: serde_json::Value,
        options: &FetchOptions,
    ) -> Result<serde_json::Value, DomainError> {
        let url = graphql_url(&self.api_base_url);
        let cancel = &options.cancel;
        let telemetry = &options.telemetry;
        let sent = Sent {
            api: GithubApi::Graphql,
            url: &url,
            etag_used: false,
        };
        let token = self.token.get();

        let mut attempt: u32 = 0;
        let mut upstream_attempt: u32 = 0;
        // GraphQL shares the REST ceilings: both spend the same token's
        // budget, though the controller only reads the core budget headers.
        let (body, _admission, _permit, mut line) = loop {
            if let Some(wait) = self.controller.graphql_wait().await {
                self.pause(wait, telemetry, cancel).await?;
                continue;
            }
            let (admission, permit) = self.admit(telemetry, cancel).await?;
            let mut request = self
                .http
                .post(&url)
                .json(&serde_json::json!({ "query": query, "variables": variables }));
            if let Some(token) = token {
                request = request.bearer_auth(token.expose());
            }
            let (outcome, took) = self.send(request, &sent, telemetry, cancel).await?;
            let response = match outcome {
                Ok(response) => response,
                Err(e) if upstream_attempt < UPSTREAM_RETRIES => {
                    drop(permit);
                    drop(admission);
                    self.back_off_upstream(&url, &e.to_string(), upstream_attempt, cancel)
                        .await?;
                    upstream_attempt += 1;
                    continue;
                }
                Err(e) => {
                    return Err(DomainError::internal(format!(
                        "GitHub GraphQL request failed: {e}"
                    )));
                }
            };

            let status = response.status();
            let seen = self.observe(response.headers(), status).await;
            if status.is_server_error() && upstream_attempt < UPSTREAM_RETRIES {
                self.count(
                    telemetry,
                    &sent,
                    status.as_u16(),
                    Outcome::Failed,
                    took,
                    &seen,
                );
                drop(permit);
                drop(admission);
                self.back_off_upstream(&url, &status.to_string(), upstream_attempt, cancel)
                    .await?;
                upstream_attempt += 1;
                continue;
            }
            let rate_limited = status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || (status == reqwest::StatusCode::FORBIDDEN && is_rate_limited(&seen));
            if rate_limited && attempt < RATE_LIMIT_RETRIES {
                self.count(
                    telemetry,
                    &sent,
                    status.as_u16(),
                    Outcome::RateLimited,
                    took,
                    &seen,
                );
                tracing::warn!(
                    %status,
                    attempt,
                    retry_after_secs = ?seen.retry_after_secs,
                    remaining = ?seen.remaining,
                    "GitHub GraphQL rate limit hit; backing off before retrying"
                );
                drop(permit);
                drop(admission);
                self.wait_without_guidance(&seen, attempt, telemetry, cancel)
                    .await?;
                attempt += 1;
                continue;
            }
            let mut line = self.count(
                telemetry,
                &sent,
                status.as_u16(),
                outcome_of(status),
                took,
                &seen,
            );

            match read_graphql(response, attempt).await? {
                GraphqlRead::Unread(e) if upstream_attempt < UPSTREAM_RETRIES => {
                    drop(permit);
                    drop(admission);
                    self.back_off_upstream(&url, &e.to_string(), upstream_attempt, cancel)
                        .await?;
                    upstream_attempt += 1;
                }
                GraphqlRead::Unread(e) => return Err(ReadFailure::Transport(e).into_error()),
                GraphqlRead::RateLimited { delay, .. } if attempt < RATE_LIMIT_RETRIES => {
                    report_graphql_budget(attempt, delay);
                    drop(permit);
                    drop(admission);
                    self.controller.hold_graphql(delay).await;
                    attempt += 1;
                }
                GraphqlRead::RateLimited { body, bytes, .. }
                | GraphqlRead::Answer { body, bytes } => {
                    line.entry.response_bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
                    self.metrics.response_bytes("POST", bytes);
                    telemetry.add_downloaded(bytes);
                    break (body, admission, permit, line);
                }
            }
        };

        let answer = graphql_answer(body);
        if let Ok(value) = &answer {
            line.entry.graphql_points = record_graphql_cost(value, telemetry);
        }
        answer
    }
}

fn record_graphql_cost(answer: &serde_json::Value, telemetry: &SessionTelemetry) -> Option<u64> {
    let cost = answer["data"]["rateLimit"]["cost"].as_u64()?;
    telemetry.add_graphql_points(cost);
    Some(cost)
}

fn unusable_answer(
    status: reqwest::StatusCode,
    rate_limited: bool,
    url: &str,
) -> Option<DomainError> {
    if status == reqwest::StatusCode::NOT_FOUND {
        return Some(DomainError::NotFound);
    }
    if rate_limited {
        return Some(DomainError::internal(format!(
            "GitHub rate limit persisted through {RATE_LIMIT_RETRIES} retries for {url}"
        )));
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        // Not a rate limit (checked above): the mirror's own token no
        // longer sees this resource - the repo went private, the token
        // was revoked, or its scopes shrank.
        return Some(DomainError::AccessLost(format!(
            "GitHub answered {status} for {url}"
        )));
    }
    (!status.is_success())
        .then(|| DomainError::internal(format!("GitHub responded with {status} for {url}")))
}

struct Sent<'a> {
    api: GithubApi,
    url: &'a str,
    etag_used: bool,
}

struct PendingLine<'t> {
    telemetry: &'t SessionTelemetry,
    entry: TelemetryEntry,
}

impl Drop for PendingLine<'_> {
    fn drop(&mut self) {
        self.telemetry.record(&self.entry);
    }
}

const fn http_method(api: GithubApi) -> &'static str {
    match api {
        GithubApi::Rest => "GET",
        GithubApi::Graphql => "POST",
    }
}

const fn request_outcome(outcome: Outcome) -> RequestOutcome {
    match outcome {
        Outcome::Fresh => RequestOutcome::Fresh,
        Outcome::NotModified => RequestOutcome::NotModified,
        Outcome::RateLimited => RequestOutcome::RateLimited,
        Outcome::Failed => RequestOutcome::Failed,
    }
}

enum GraphqlRead {
    Answer {
        body: serde_json::Value,
        bytes: usize,
    },
    Unread(reqwest::Error),
    RateLimited {
        delay: std::time::Duration,
        body: serde_json::Value,
        bytes: usize,
    },
}

async fn read_graphql(
    response: reqwest::Response,
    attempt: u32,
) -> Result<GraphqlRead, DomainError> {
    let status = response.status();
    if !status.is_success() {
        return Err(DomainError::internal(format!(
            "GitHub GraphQL responded with {status}"
        )));
    }
    let headers = response.headers().clone();
    let raw = match read_body(response).await {
        Ok(raw) => raw,
        Err(ReadFailure::Transport(e)) => return Ok(GraphqlRead::Unread(e)),
        Err(failure) => return Err(failure.into_error()),
    };
    let bytes = raw.len();
    let body: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|e| DomainError::internal(format!("GitHub GraphQL decode failed: {e}")))?;
    if graphql_rate_limited(&body) {
        return Ok(GraphqlRead::RateLimited {
            delay: retry_delay(&headers, attempt),
            body,
            bytes,
        });
    }
    Ok(GraphqlRead::Answer { body, bytes })
}

fn report_graphql_budget(attempt: u32, delay: std::time::Duration) {
    tracing::warn!(
        attempt,
        delay_secs = delay.as_secs(),
        "GitHub GraphQL budget exhausted; backing off before retrying"
    );
}

fn graphql_answer(body: serde_json::Value) -> Result<serde_json::Value, DomainError> {
    if let Some(errors) = body.get("errors").and_then(serde_json::Value::as_array)
        && !errors.is_empty()
    {
        if body.get("data").is_none_or(serde_json::Value::is_null) {
            return Err(graphql_refused(errors));
        }
        tracing::warn!(
            count = errors.len(),
            answer = ?errors,
            "GitHub answered a GraphQL query in part; keeping the data it sent"
        );
    }

    Ok(body)
}

const MAX_REDIRECTS: usize = 10;

impl GithubClient {
    async fn wait_for_room(
        &self,
        requests: u32,
        options: &FetchOptions,
    ) -> Result<(), DomainError> {
        let asked = Instant::now();
        tokio::select! {
            parked = self.controller.await_answer_room(requests) => {
                if parked {
                    options.telemetry.add_rate_limit_wait(asked.elapsed());
                }
                Ok(())
            }
            () = options.cancel.cancelled() => Err(DomainError::Cancelled),
        }
    }

    async fn clear_cached_pages(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        owner: &str,
        name: Option<&str>,
        repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        let prefixes = self.cache_prefixes(owner, name, repo_ids);
        let prefixes: Vec<&str> = prefixes.iter().map(String::as_str).collect();
        self.cache.clear(scope, tenant_id, &prefixes).await
    }

    async fn cached_pages_size(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        owner: &str,
        name: &str,
        repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        let prefixes = self.cache_prefixes(owner, Some(name), repo_ids);
        let prefixes: Vec<&str> = prefixes.iter().map(String::as_str).collect();
        self.cache.size(scope, tenant_id, &prefixes).await
    }

    async fn expire_cached_pages(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        fetched_before: DateTime<Utc>,
    ) -> Result<u64, DomainError> {
        self.cache.expire(scope, tenant_id, fetched_before).await
    }

    async fn fetch_rate_limit(&self) -> Result<Vec<RateLimitQuota>, DomainError> {
        let url = format!("{}/rate_limit", self.api_base_url.trim_end_matches('/'));
        let mut request = self
            .http
            .get(&url)
            .header("Accept", ACCEPT_JSON)
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION);
        if let Some(token) = self.token.get() {
            request = request.bearer_auth(token.expose());
        }
        let body: serde_json::Value = request
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| DomainError::internal(format!("GET /rate_limit failed: {e}")))?
            .json()
            .await
            .map_err(|e| DomainError::internal(format!("GET /rate_limit decode failed: {e}")))?;
        let resources = body
            .get("resources")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| DomainError::internal("GET /rate_limit answered without resources"))?;
        let mut quotas: Vec<RateLimitQuota> = resources
            .iter()
            .map(|(resource, pool)| RateLimitQuota {
                resource: resource.clone(),
                limit: pool
                    .get("limit")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                remaining: pool
                    .get("remaining")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                used: pool
                    .get("used")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                reset_at: pool
                    .get("reset")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|secs| Utc.timestamp_opt(secs, 0).single()),
            })
            .collect();
        quotas.sort_by_key(|quota| match quota.resource.as_str() {
            "core" => (0, String::new()),
            "graphql" => (1, String::new()),
            other => (2, other.to_owned()),
        });
        Ok(quotas)
    }
}

#[path = "github_port.rs"]
mod github_port;

#[path = "github_json.rs"]
mod github_json;

#[cfg(test)]
#[path = "client_tests.rs"]
#[allow(
    clippy::unwrap_used,
    reason = "a panic in these tests is the failure report"
)]
mod client_tests;

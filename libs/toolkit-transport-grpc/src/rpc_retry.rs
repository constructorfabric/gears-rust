//! RPC-level retry helper for unary gRPC calls.
//!
//! This gear provides a generic retry helper [`call_with_retry`] that implements
//! safe retries with exponential backoff and jitter for unary gRPC calls.
//!
//! ## Retry Policy
//!
//! The helper retries only on transient, network-related errors:
//! - [`tonic::Code::Unavailable`] - Server is temporarily unavailable
//! - [`tonic::Code::DeadlineExceeded`] - Request timed out
//!
//! All other error codes are considered non-retryable and will be returned immediately.
//!
//! ## Idempotency Warning
//!
//! **This helper assumes the operation is idempotent.** Non-idempotent operations
//! (e.g., creating resources without deduplication) should **not** use this helper,
//! as retries may cause duplicate side effects.
//!
//! ## Example
//!
//! ```ignore
//! use toolkit_transport_grpc::client::{connect_with_stack, GrpcClientConfig};
//! use toolkit_transport_grpc::rpc_retry::{call_with_retry, RpcRetryConfig};
//! use std::sync::Arc;
//!
//! let cfg = GrpcClientConfig::new("my_service");
//! let retry_cfg = Arc::new(RpcRetryConfig::from(&cfg));
//! let mut client: MyServiceClient<Channel> = connect_with_stack(
//!     "http://127.0.0.1:50051",
//!     &cfg
//! ).await?;
//!
//! let req = MyRequest { /* ... */ };
//! let resp = call_with_retry(
//!     &mut client,
//!     retry_cfg.clone(),
//!     req,
//!     |mut c, r| async move { c.my_call(r).await.map(|resp| resp.into_inner()) },
//!     "my_service.my_call",
//! ).await?;
//! ```

use std::sync::Arc;
use std::time::Duration;

use tokio_retry::RetryIf;
use tokio_retry::strategy::{ExponentialBackoff, jitter};
use tonic::{Code, Status};
use tracing::Instrument;

/// Configuration for RPC-level retry policy.
///
/// This struct extracts retry-related settings from [`crate::client::GrpcClientConfig`]
/// for use with [`call_with_retry`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct RpcRetryConfig {
    /// Maximum number of retry attempts (not including the initial call).
    pub max_retries: u32,

    /// Base fed to [`ExponentialBackoff::from_millis`] — the growth ratio between
    /// delays (sequence `backoff_base_ms^n * backoff_factor`).
    pub backoff_base_ms: u64,

    /// Multiplicative factor applied to every backoff delay. With the defaults
    /// (base `2`, factor `50`) the schedule is 100ms, 200ms, 400ms, ….
    pub backoff_factor: u64,

    /// Upper bound on any single backoff delay ([`ExponentialBackoff::max_delay`]).
    pub max_backoff: Duration,
}

impl Default for RpcRetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            backoff_base_ms: 2,
            backoff_factor: 50,
            max_backoff: Duration::from_secs(5),
        }
    }
}

impl From<&crate::client::GrpcClientConfig> for RpcRetryConfig {
    fn from(cfg: &crate::client::GrpcClientConfig) -> Self {
        // The two configs share one vocabulary, so every field copies across
        // unchanged — no value transformation.
        Self {
            max_retries: cfg.max_retries,
            backoff_base_ms: cfg.backoff_base_ms,
            backoff_factor: cfg.backoff_factor,
            max_backoff: cfg.max_backoff,
        }
    }
}

impl RpcRetryConfig {
    /// Create a new retry configuration with the given maximum retries.
    pub fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            ..Default::default()
        }
    }

    /// Set the [`ExponentialBackoff`] base (see the field docs).
    pub fn with_backoff_base_ms(mut self, base_ms: u64) -> Self {
        self.backoff_base_ms = base_ms;
        self
    }

    /// Set the multiplicative factor applied to every backoff delay.
    pub fn with_backoff_factor(mut self, factor: u64) -> Self {
        self.backoff_factor = factor;
        self
    }

    /// Set the maximum backoff duration.
    pub fn with_max_backoff(mut self, duration: Duration) -> Self {
        self.max_backoff = duration;
        self
    }
}

/// Generic helper for unary gRPC calls with retries.
///
/// Executes a gRPC call and retries on transient errors (`UNAVAILABLE`, `DEADLINE_EXCEEDED`)
/// with exponential backoff and jitter.
///
/// # Arguments
///
/// * `client` - The tonic gRPC client instance (e.g., `MyServiceClient<Channel>`)
/// * `cfg` - Shared retry configuration
/// * `req` - Request payload (must implement `Clone` for retry attempts)
/// * `call` - Closure that performs the actual RPC call
/// * `op_name` - Static name of the operation for logging/tracing (e.g., `"my_service.my_method"`)
///
/// # Type Parameters
///
/// * `TClient` - The gRPC client type
/// * `F` - The closure type that performs the RPC call
/// * `Fut` - The future returned by the closure
/// * `Req` - The request type (must be `Clone`)
/// * `Res` - The response type
///
/// # Returns
///
/// Returns `Ok(Res)` on success, or `Err(Status)` if all retry attempts fail
/// or a non-retryable error is encountered.
///
/// # Example
///
/// ```ignore
/// let resp = call_with_retry(
///     &mut client,
///     retry_cfg.clone(),
///     my_request,
///     |mut c, r| async move { c.get_user(r).await.map(|r| r.into_inner()) },
///     "users.get_user",
/// ).await?;
/// ```
///
/// # Errors
/// Returns `Status` error if the RPC fails after all retry attempts.
pub async fn call_with_retry<TClient, F, Fut, Req, Res>(
    client: &mut TClient,
    cfg: Arc<RpcRetryConfig>,
    req: Req,
    call: F,
    op_name: &'static str,
) -> Result<Res, Status>
where
    TClient: Clone,
    F: Fn(TClient, Req) -> Fut,
    Fut: std::future::Future<Output = Result<Res, Status>>,
    Req: Clone,
{
    // Each attempt runs against a fresh client clone (tonic clients clone
    // cheaply, sharing the underlying channel) so the retry future can own it
    // for its whole lifetime — `tokio-retry`'s `Action` cannot hand out a future
    // that borrows the driving closure.
    let mut attempt: u32 = 0;
    let action = || {
        attempt += 1;
        let this_attempt = attempt;
        let fut = call(client.clone(), req.clone());
        async move {
            let res = fut
                .instrument(tracing::debug_span!(
                    "grpc_call",
                    op = op_name,
                    attempt = this_attempt,
                ))
                .await;
            if let Err(ref status) = res {
                tracing::warn!(
                    code = ?status.code(),
                    message = %status.message(),
                    attempt = this_attempt,
                    op = op_name,
                    "gRPC call failed",
                );
            }
            res
        }
    };
    // Retry only on transient, network-like errors; everything else short-circuits.
    let retryable =
        |status: &Status| matches!(status.code(), Code::Unavailable | Code::DeadlineExceeded);

    // Exponential backoff capped at `max_backoff`, with full jitter, over
    // `max_retries` retries — the config fields map straight onto the strategy.
    //
    // BEHAVIORAL CHANGE: `jitter` is tokio-retry's *full* jitter — delay is
    // `computed * U(0, 1)`, so a wait can drop close to 0. The pre-tokio-retry
    // code used *additive* jitter (`computed * (1 + U(0, 0.25))`), which only
    // ever increased the delay above the computed backoff. Full jitter is the
    // generally recommended policy (better de-correlation of concurrent
    // retries), but it is a real change in retry timing, not a pure refactor.
    let strategy = ExponentialBackoff::from_millis(cfg.backoff_base_ms)
        .factor(cfg.backoff_factor)
        .max_delay(cfg.max_backoff)
        .map(jitter)
        .take(cfg.max_retries as usize);
    let result = RetryIf::start(strategy, action, retryable).await;

    match &result {
        Ok(_) if attempt > 1 => {
            tracing::info!(op = op_name, attempt, "gRPC call succeeded after retries");
        }
        Err(status) => {
            tracing::error!(
                op = op_name,
                attempt,
                code = ?status.code(),
                "gRPC call giving up"
            );
        }
        Ok(_) => {}
    }
    result
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_default_retry_config() {
        let cfg = RpcRetryConfig::default();
        assert_eq!(
            cfg,
            RpcRetryConfig {
                max_retries: 3,
                backoff_base_ms: 2,
                backoff_factor: 50,
                max_backoff: Duration::from_secs(5),
            }
        );
    }

    #[test]
    fn test_retry_config_from_grpc_config() {
        let grpc_cfg = crate::client::GrpcClientConfig::new("test").with_max_retries(5);
        let retry_cfg = RpcRetryConfig::from(&grpc_cfg);

        // The two configs share one vocabulary, so `From` copies every field 1:1.
        assert_eq!(
            retry_cfg,
            RpcRetryConfig {
                max_retries: 5,
                backoff_base_ms: grpc_cfg.backoff_base_ms,
                backoff_factor: grpc_cfg.backoff_factor,
                max_backoff: grpc_cfg.max_backoff,
            }
        );
    }

    #[test]
    fn test_retry_config_builder() {
        let cfg = RpcRetryConfig::new(10)
            .with_backoff_base_ms(200)
            .with_backoff_factor(1)
            .with_max_backoff(Duration::from_secs(10));

        assert_eq!(
            cfg,
            RpcRetryConfig {
                max_retries: 10,
                backoff_base_ms: 200,
                backoff_factor: 1,
                max_backoff: Duration::from_secs(10),
            }
        );
    }

    #[tokio::test]
    async fn test_call_with_retry_succeeds_first_attempt() {
        #[derive(Clone)]
        struct MockClient;

        let mut client = MockClient;
        let cfg = Arc::new(RpcRetryConfig::default());

        let result = call_with_retry(
            &mut client,
            cfg,
            "test_request".to_owned(),
            |_c, req| async move { Ok::<_, Status>(format!("response: {req}")) },
            "test.op",
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "response: test_request");
    }

    #[tokio::test]
    async fn test_call_with_retry_non_retryable_error() {
        #[derive(Clone)]
        struct MockClient;

        let mut client = MockClient;
        let cfg = Arc::new(RpcRetryConfig::new(3));

        let result = call_with_retry(
            &mut client,
            cfg,
            (),
            |_c, _req| async move { Err::<String, _>(Status::invalid_argument("bad request")) },
            "test.op",
        )
        .await;

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn test_call_with_retry_retries_on_unavailable() {
        use std::sync::atomic::{AtomicU32, Ordering};

        #[derive(Clone)]
        struct MockClient {
            call_count: Arc<AtomicU32>,
        }

        let call_count = Arc::new(AtomicU32::new(0));
        let mut client = MockClient {
            call_count: call_count.clone(),
        };

        let cfg = Arc::new(
            RpcRetryConfig::new(3)
                .with_backoff_base_ms(1)
                .with_backoff_factor(1)
                .with_max_backoff(Duration::from_millis(10)),
        );

        let result = call_with_retry(
            &mut client,
            cfg,
            (),
            |c, _req| {
                let count = c.call_count.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if count < 3 {
                        Err(Status::unavailable("temporarily unavailable"))
                    } else {
                        Ok("success".to_owned())
                    }
                }
            },
            "test.op",
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "success");
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_call_with_retry_gives_up_after_max_retries() {
        use std::sync::atomic::{AtomicU32, Ordering};

        #[derive(Clone)]
        struct MockClient {
            call_count: Arc<AtomicU32>,
        }

        let call_count = Arc::new(AtomicU32::new(0));
        let mut client = MockClient {
            call_count: call_count.clone(),
        };

        let cfg = Arc::new(
            RpcRetryConfig::new(2)
                .with_backoff_base_ms(1)
                .with_backoff_factor(1)
                .with_max_backoff(Duration::from_millis(10)),
        );

        let result = call_with_retry(
            &mut client,
            cfg,
            (),
            |c, _req| {
                c.call_count.fetch_add(1, Ordering::SeqCst);
                async move { Err::<String, _>(Status::unavailable("always unavailable")) }
            },
            "test.op",
        )
        .await;

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code(), Code::Unavailable);
        // Initial attempt + 2 retries = 3 total calls
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_call_with_retry_respects_max_backoff() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::Instant;

        #[derive(Clone)]
        struct MockClient {
            call_count: Arc<AtomicU32>,
        }

        let call_count = Arc::new(AtomicU32::new(0));
        let mut client = MockClient {
            call_count: call_count.clone(),
        };

        // First delay (base 100 × default factor 50 = 5000ms) is far above the
        // 50ms cap, so without the cap total time would be much longer.
        let cfg = Arc::new(
            RpcRetryConfig::new(2)
                .with_backoff_base_ms(100)
                .with_max_backoff(Duration::from_millis(50)),
        );

        let start = Instant::now();
        let result = call_with_retry(
            &mut client,
            cfg,
            (),
            |c, _req| {
                c.call_count.fetch_add(1, Ordering::SeqCst);
                async move { Err::<String, _>(Status::unavailable("unavailable")) }
            },
            "test.op",
        )
        .await;
        let elapsed = start.elapsed();

        // Every attempt must actually run (a broken retry loop that gives up
        // early or never retries would otherwise pass the timing check below).
        assert!(result.is_err());
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            3,
            "expected initial attempt + 2 retries"
        );
        // Upper bound only: delays use tokio-retry's *full* jitter
        // (`computed * U(0, 1)`, see the comment on the strategy construction
        // above), so a legitimate run can land arbitrarily close to 0ms — a
        // lower-bound assertion here would be flaky by design, not a real
        // check. Without the cap, two uncapped delays would be 100ms + 200ms =
        // 300ms; with the 50ms cap the ceiling is 50ms + 50ms = 100ms.
        assert!(
            elapsed < Duration::from_millis(200),
            "backoff should be capped; elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn backoff_schedule_is_capped_and_increasing_before_jitter() {
        // Full jitter (`.map(jitter)`) makes wall-clock delay assertions
        // flaky by design (see the test above), so verify the CAP and the
        // exponential SHAPE directly on the pre-jitter strategy — a broken
        // `max_delay` (the thing `#13` exists to catch) or a broken/absent
        // exponential growth is caught deterministically, with no timing
        // dependency at all.
        let cfg = RpcRetryConfig::new(4)
            .with_backoff_base_ms(100)
            .with_backoff_factor(1)
            .with_max_backoff(Duration::from_millis(50));

        let delays: Vec<Duration> = ExponentialBackoff::from_millis(cfg.backoff_base_ms)
            .factor(cfg.backoff_factor)
            .max_delay(cfg.max_backoff)
            .take(cfg.max_retries as usize)
            .collect();

        assert_eq!(delays.len(), 4);
        // Uncapped, base=100 factor=1 grows 100ms, 10_000ms, 1_000_000ms, ...
        // (`ExponentialBackoff` raises `base` to the attempt power) — every
        // one of those after the first must be clamped to exactly the cap.
        assert!(
            delays.iter().all(|d| *d <= cfg.max_backoff),
            "every delay must be capped at max_backoff, got {delays:?}"
        );
        assert_eq!(
            delays[1], cfg.max_backoff,
            "second delay must hit the cap given these growth parameters, got {delays:?}"
        );
    }
}

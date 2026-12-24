//! Plugin API trait for `AuthZ` resolver implementations.

use std::future::Future;
use std::num::NonZeroUsize;

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use serde::Deserialize;
/// The semaphore type of [`BatchConcurrency::in_flight`], so plugins need no
/// direct `tokio` dependency.
pub use tokio::sync::Semaphore;

use crate::batch::EvaluationBatchRequest;
#[cfg(doc)]
use crate::batch::EvaluationsSemantic;
use crate::error::AuthZResolverError;
use crate::models::{EvaluationRequest, EvaluationResponse};

/// Plugin API trait for `AuthZ` resolver implementations.
///
/// Each plugin registers this trait with a scoped `ClientHub` entry
/// using its GTS instance ID as the scope.
#[async_trait]
pub trait AuthZResolverPluginClient: Send + Sync {
    /// Evaluate an authorization request.
    ///
    /// # Errors
    ///
    /// - `NoPluginAvailable` if no plugin can handle the request
    /// - `ServiceUnavailable` if the plugin is not available yet
    /// - `Internal` for unexpected errors
    async fn evaluate(
        &self,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, AuthZResolverError>;

    /// Evaluate a batch the resolver has validated
    /// ([`EvaluationBatchRequest::validate`]): every item resolves, and the
    /// top-level defaults are kept once rather than copied into every item.
    /// [`EvaluationBatchRequest::requests`] builds each item's complete
    /// request when it is evaluated; a plugin backed by a remote PDP may
    /// instead forward the compact batch as is.
    ///
    /// Returns the decisions for the evaluated prefix of the items, in request
    /// order: all of them for [`EvaluationsSemantic::ExecuteAll`]; up to and
    /// including the first denial for [`EvaluationsSemantic::DenyOnFirstDeny`]
    /// (the semantic is [`EvaluationBatchRequest::semantic`]). Every result
    /// must equal what [`evaluate`](Self::evaluate) returns for the same
    /// resolved item, and every denial must carry `deny_reason.error_code`.
    ///
    /// Cancellation: the resolver drops this future when the batch deadline
    /// expires or the caller disconnects, and the fan-out helper drops
    /// in-flight per-item `evaluate` futures after a short-circuit or an item
    /// error. Either may happen at any `.await`, so implementations must be
    /// read-only or otherwise safe to cancel (work shared across items
    /// included).
    ///
    /// Required, with no default body: a plugin backed by a remote PDP must not
    /// silently turn one batch into one outbound request per item. Local
    /// plugins call [`evaluate_batch_concurrently`]
    /// explicitly.
    ///
    /// Load bounds are the plugin's own: it bounds the work a batch puts on
    /// its backend (for example the Tenant Resolver or a remote PDP). A plugin
    /// that evaluates items one by one keeps a [`BatchConcurrency`], built from
    /// its configuration's [`BatchConcurrencyConfig`], and passes it to the
    /// fan-out helper. The resolver's batch deadline covers the whole call,
    /// waits for the plugin's permits included.
    ///
    /// # Errors
    ///
    /// An error for any item is an error for the whole batch (same variants as
    /// [`evaluate`](Self::evaluate)).
    async fn evaluate_batch(
        &self,
        batch: &EvaluationBatchRequest,
    ) -> Result<Vec<EvaluationResponse>, AuthZResolverError>;
}

/// The `batch` section of a plugin's configuration: how many item
/// evaluations its batches may run at once. Plugins that fan a batch out
/// over `evaluate` embed it and build a [`BatchConcurrency`] from it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BatchConcurrencyConfig {
    /// Item evaluations in flight per batch (`1..=`[`MAX_BATCH_CONCURRENCY`]).
    pub max_concurrency: usize,
    /// Item evaluations in flight across all batches in the process; at least
    /// `max_concurrency`, at most [`MAX_BATCH_IN_FLIGHT`].
    pub max_in_flight: usize,
}

impl Default for BatchConcurrencyConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 8,
            max_in_flight: 64,
        }
    }
}

/// Upper bound of [`BatchConcurrencyConfig::max_concurrency`].
pub const MAX_BATCH_CONCURRENCY: usize = 64;
/// Upper bound of [`BatchConcurrencyConfig::max_in_flight`].
pub const MAX_BATCH_IN_FLIGHT: usize = 4096;

impl BatchConcurrencyConfig {
    /// Checks both bounds.
    ///
    /// # Errors
    ///
    /// The first out-of-range key, named in the error.
    pub fn validate(&self) -> Result<(), BatchConcurrencyError> {
        if !(1..=MAX_BATCH_CONCURRENCY).contains(&self.max_concurrency) {
            return Err(BatchConcurrencyError {
                key: "max_concurrency",
                reason: format!(
                    "must be in 1..={MAX_BATCH_CONCURRENCY}, got {}",
                    self.max_concurrency
                ),
            });
        }
        if self.max_in_flight < self.max_concurrency || self.max_in_flight > MAX_BATCH_IN_FLIGHT {
            return Err(BatchConcurrencyError {
                key: "max_in_flight",
                reason: format!(
                    "must be in max_concurrency ({})..={MAX_BATCH_IN_FLIGHT}, got {}",
                    self.max_concurrency, self.max_in_flight
                ),
            });
        }
        Ok(())
    }
}

/// An out-of-range [`BatchConcurrencyConfig`] value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("batch.{key} {reason}")]
pub struct BatchConcurrencyError {
    key: &'static str,
    reason: String,
}

/// A plugin's batch load bounds: at most `max_concurrency` items of one batch
/// at once, and one permit of a process-wide semaphore per item in flight,
/// shared by all of the plugin's batches.
#[derive(Debug)]
pub struct BatchConcurrency {
    max_concurrency: NonZeroUsize,
    in_flight: Semaphore,
}

impl BatchConcurrency {
    /// Bounds with `max_concurrency` items per batch and `max_in_flight`
    /// permits process-wide, without range checks.
    #[must_use]
    pub fn new(max_concurrency: NonZeroUsize, max_in_flight: usize) -> Self {
        Self {
            max_concurrency,
            in_flight: Semaphore::new(max_in_flight),
        }
    }

    /// Bounds from a plugin's configuration.
    ///
    /// # Errors
    ///
    /// [`BatchConcurrencyError`] when a value is out of range.
    pub fn from_config(config: &BatchConcurrencyConfig) -> Result<Self, BatchConcurrencyError> {
        config.validate()?;
        let max_concurrency =
            NonZeroUsize::new(config.max_concurrency).unwrap_or(NonZeroUsize::MIN);
        Ok(Self::new(max_concurrency, config.max_in_flight))
    }

    /// Items of one batch evaluated at once.
    #[must_use]
    pub fn max_concurrency(&self) -> NonZeroUsize {
        self.max_concurrency
    }

    /// The process-wide semaphore; each item in flight holds one permit.
    #[must_use]
    pub fn in_flight(&self) -> &Semaphore {
        &self.in_flight
    }
}

impl Default for BatchConcurrency {
    fn default() -> Self {
        let config = BatchConcurrencyConfig::default();
        Self::new(
            NonZeroUsize::new(config.max_concurrency).unwrap_or(NonZeroUsize::MIN),
            config.max_in_flight,
        )
    }
}

/// Bounded, order-preserving fan-out of a plugin batch over its per-item
/// `evaluate`.
///
/// Runs at most `limits.max_concurrency()` evaluations at once and yields
/// results in request order. Each item's [`EvaluationRequest`] is built from
/// `batch` only when the item is picked up, so at most that many items hold
/// copies of the batch defaults at a time. Each evaluation waits for a permit
/// of `limits.in_flight()`, the plugin's process-wide semaphore shared by all
/// batches, and holds it only until it finishes, so a freed permit goes to the
/// next waiting item of any batch.
/// For a short-circuit semantic it stops after the stopping item; dropping the
/// stream cancels later evaluations still in flight or waiting for a permit.
/// An error for any item fails the whole batch. Each result equals an
/// independent `evaluate` of the same request, so batch and single evaluation
/// agree by construction. Local plugins call it explicitly from
/// [`AuthZResolverPluginClient::evaluate_batch`].
///
/// # Errors
///
/// The first item error, in request order. `Internal` if the semaphore is
/// closed, or if an item does not resolve (the resolver validates batches
/// before plugins see them).
pub async fn evaluate_batch_concurrently<F, Fut>(
    batch: &EvaluationBatchRequest,
    limits: &BatchConcurrency,
    mut evaluate: F,
) -> Result<Vec<EvaluationResponse>, AuthZResolverError>
where
    F: FnMut(EvaluationRequest) -> Fut,
    Fut: Future<Output = Result<EvaluationResponse, AuthZResolverError>>,
{
    let semantic = batch.semantic();
    // `buffered` pulls the next item only when one of its `max_concurrency`
    // slots is free, so items are built as they are picked up, not up front.
    let mut pending = stream::iter(batch.requests())
        .map(|request| {
            // Futures are lazy: nothing of `evaluate` runs before the permit.
            let evaluation = request.map(&mut evaluate);
            async move {
                let evaluation = evaluation
                    .map_err(|e| AuthZResolverError::Internal(format!("invalid batch: {e}")))?;
                let _permit = limits.in_flight.acquire().await.map_err(|_| {
                    AuthZResolverError::Internal("batch in-flight semaphore closed".to_owned())
                })?;
                evaluation.await
            }
        })
        .buffered(limits.max_concurrency.get());
    let mut evaluations = Vec::new();
    while let Some(result) = pending.next().await {
        let response = result.map_err(|e| with_item_index(e, evaluations.len()))?;
        let stop = semantic.stops_after(&response);
        evaluations.push(response);
        if stop {
            break;
        }
    }
    Ok(evaluations)
}

/// Names the failing item in a batch error, keeping its variant (and so its
/// `503`/`500` classification). The resolver logs it once, at its boundary.
fn with_item_index(error: AuthZResolverError, index: usize) -> AuthZResolverError {
    match error {
        AuthZResolverError::ServiceUnavailable(msg) => {
            AuthZResolverError::ServiceUnavailable(format!("batch item {index}: {msg}"))
        }
        AuthZResolverError::Internal(msg) => {
            AuthZResolverError::Internal(format!("batch item {index}: {msg}"))
        }
        AuthZResolverError::NoPluginAvailable => AuthZResolverError::NoPluginAvailable,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "plugin_api_tests.rs"]
mod plugin_api_tests;

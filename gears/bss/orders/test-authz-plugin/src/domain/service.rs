//! Service implementation for the e2e policy `AuthZ` resolver plugin.

use std::sync::Arc;

use authz_resolver_sdk::plugin_api::BatchConcurrency;
use toolkit_macros::domain_model;

use super::policy::Policy;

/// The plugin service: answers every evaluation from one compiled [`Policy`].
#[domain_model]
#[derive(Debug, Clone)]
pub struct Service {
    pub(super) policy: Arc<Policy>,
    /// Bounds of batch fan-out (the config's `batch` section).
    pub(super) batch_concurrency: Arc<BatchConcurrency>,
}

impl Service {
    /// Create a service over a compiled policy.
    #[must_use]
    pub fn new(policy: Policy) -> Self {
        Self {
            policy: Arc::new(policy),
            batch_concurrency: Arc::default(),
        }
    }

    /// Use `limits` to bound batch fan-out instead of the defaults.
    #[must_use]
    pub fn with_batch_concurrency(mut self, limits: BatchConcurrency) -> Self {
        self.batch_concurrency = Arc::new(limits);
        self
    }

    /// The compiled policy this service answers from.
    #[must_use]
    pub fn policy(&self) -> &Policy {
        &self.policy
    }
}

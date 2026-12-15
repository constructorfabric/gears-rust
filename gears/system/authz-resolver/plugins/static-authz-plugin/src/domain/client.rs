// Updated: 2026-04-07 by Constructor Tech
//! Client implementation for the static `AuthZ` resolver plugin.

use async_trait::async_trait;
use authz_resolver_sdk::plugin_api::evaluate_batch_concurrently;
use authz_resolver_sdk::{
    AuthZResolverError, AuthZResolverPluginClient, EvaluationBatchRequest, EvaluationRequest,
    EvaluationResponse,
};

use super::service::Service;

#[async_trait]
impl AuthZResolverPluginClient for Service {
    async fn evaluate(
        &self,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, AuthZResolverError> {
        Ok(self.evaluate(&request))
    }

    async fn evaluate_batch(
        &self,
        batch: &EvaluationBatchRequest,
    ) -> Result<Vec<EvaluationResponse>, AuthZResolverError> {
        // Local policy: fan out over `evaluate`, bounded and in request order,
        // so each result equals an independent single evaluation. The helper
        // builds each item's request when it picks the item up and applies
        // this plugin's `batch` limits.
        evaluate_batch_concurrently(batch, &self.batch_concurrency, |request| async move {
            Ok(self.evaluate(&request))
        })
        .await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "client_tests.rs"]
mod client_tests;

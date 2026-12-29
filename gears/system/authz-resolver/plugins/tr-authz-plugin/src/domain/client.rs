// Created: 2026-02-09 by Constructor Tech
// Updated: 2026-04-29 by Constructor Tech

//! Client implementation for the TR `AuthZ` resolver plugin.

use async_trait::async_trait;
use authz_resolver_sdk::plugin_api::evaluate_batch_concurrently;
use authz_resolver_sdk::{
    AuthZResolverError, AuthZResolverPluginClient, EvaluationBatchRequest, EvaluationRequest,
    EvaluationResponse,
};

use super::service::{BatchTenants, Service};

#[async_trait]
impl AuthZResolverPluginClient for Service {
    async fn evaluate(
        &self,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, AuthZResolverError> {
        self.evaluate(&request).await
    }

    async fn evaluate_batch(
        &self,
        batch: &EvaluationBatchRequest,
    ) -> Result<Vec<EvaluationResponse>, AuthZResolverError> {
        // Local policy: fan out over `evaluate`, bounded and in request order,
        // so each result equals an independent single evaluation. The helper
        // builds each item's request when it picks the item up and applies
        // this plugin's `batch` limits.
        let tenants = &BatchTenants::default();
        evaluate_batch_concurrently(batch, &self.batch_concurrency, |request| async move {
            self.evaluate_with_tenants(&request, Some(tenants)).await
        })
        .await
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;

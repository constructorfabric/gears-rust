//! Non-binding purchase assessment and the seller hold-policy read (D-558, D-559).
use crate::infra::commercial_terms::CommercialTermsService;
use bss_pricing_sdk::assessment::{
    BasketAssessment, BasketAssessmentQuery, HoldPolicy, HoldPolicyQuery, PricingAssessmentV1,
};
use std::sync::Arc;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
/// Assessment capability over the commercial service `check` uses, so both judge a sale by the
/// same rules. It never writes.
pub struct PricingAssessmentProvider {
    service: Arc<CommercialTermsService>,
}
impl PricingAssessmentProvider {
    /// Share the commercial service with the sellability and acceptance capabilities.
    #[must_use]
    pub fn new(service: Arc<CommercialTermsService>) -> Self {
        Self { service }
    }
}
#[async_trait::async_trait]
impl PricingAssessmentV1 for PricingAssessmentProvider {
    async fn assess(
        &self,
        ctx: &SecurityContext,
        query: BasketAssessmentQuery,
    ) -> Result<BasketAssessment, CanonicalError> {
        self.service.assess(ctx, query).await
    }
    async fn hold_policy(
        &self,
        ctx: &SecurityContext,
        _query: HoldPolicyQuery,
    ) -> Result<HoldPolicy, CanonicalError> {
        // The read has no parameters; the query exists for the contract IR.
        self.service.hold_policy(ctx).await
    }
}

//! Authorization fixtures shared by consumer tests (`test-util` feature).

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::api::AuthZResolverApi;
use crate::batch::{
    EvaluationBatchRequest, EvaluationBatchResponse, check_batch_results, malformed_results,
};

/// A permitting PDP with an empty tenant branch and an optional live OR branch.
///
/// Tests empty query results, refused permission gates, and live alternatives.
pub struct EmptyScopePdp {
    /// Include a live branch for the request subject's tenant.
    pub live: bool,
}
#[async_trait::async_trait]
impl crate::AuthZResolverApi for EmptyScopePdp {
    async fn evaluate(
        &self,
        _: toolkit_security::PlatformSecurityContext,
        request: crate::EvaluationRequest,
    ) -> Result<crate::EvaluationResponse, toolkit::api::canonical_prelude::CanonicalError> {
        use crate::constraints::{Constraint, InPredicate, Predicate};
        let mut constraints = vec![Constraint {
            predicates: vec![Predicate::In(InPredicate::new(
                toolkit_security::pep_properties::OWNER_TENANT_ID,
                Vec::<Uuid>::new(),
            ))],
        }];
        if self.live {
            let tenant = request
                .subject
                .properties
                .get("tenant_id")
                .and_then(|v| v.as_str())
                .and_then(|v| Uuid::parse_str(v).ok())
                .unwrap_or(Uuid::nil());
            constraints.push(Constraint {
                predicates: vec![Predicate::In(InPredicate::new(
                    toolkit_security::pep_properties::OWNER_TENANT_ID,
                    [tenant],
                ))],
            });
        }
        Ok(crate::EvaluationResponse {
            decision: true,
            context: crate::EvaluationResponseContext {
                constraints,
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: crate::EvaluationBatchRequest,
    ) -> Result<crate::EvaluationBatchResponse, toolkit::api::canonical_prelude::CanonicalError>
    {
        evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Sequential batch evaluation over [`AuthZResolverApi::evaluate`].
///
/// Validates the request (with no item limit), evaluates each item in order,
/// building its request only then, stops as the semantic requires, and fails
/// the whole call on the first error. Meant for test doubles and other
/// adapters that deliberately evaluate a batch one item at a time; it is never
/// applied implicitly.
///
/// The results are checked against the batch contract as the resolver checks a
/// plugin's ([`check_batch_results`]), so a test double cannot return a batch
/// the real resolver would reject, such as a denial without
/// `deny_reason.error_code`.
///
/// # Errors
///
/// The validation error, the first evaluation error, or `Internal` when the
/// results break the batch contract.
pub async fn evaluate_batch_sequentially<A>(
    api: &A,
    ctx: PlatformSecurityContext,
    req: EvaluationBatchRequest,
) -> Result<EvaluationBatchResponse, CanonicalError>
where
    A: AuthZResolverApi + ?Sized,
{
    req.validate(None)?;
    let semantic = req.semantic();
    let mut evaluations = Vec::with_capacity(req.evaluations.len());
    for request in req.requests() {
        let response = api.evaluate(ctx.clone(), request?).await?;
        let stop = semantic.stops_after(&response);
        evaluations.push(response);
        if stop {
            break;
        }
    }
    check_batch_results(&evaluations, req.evaluations.len(), semantic)
        .map_err(|e| malformed_results(&e))?;
    Ok(EvaluationBatchResponse { evaluations })
}

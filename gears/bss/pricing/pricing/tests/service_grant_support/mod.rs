//! The recording service-read policy of the D-555 receipt tests (`fulfilment_holds.rs`) and the
//! D-567 read-contract tests (`pricing_read_sdk.rs`): one policy, so the two decisions' tests
//! measure the same decision point.
#![allow(dead_code, reason = "each test binary uses part of the module")]
use authz_resolver_sdk::models::TenantMode;
use std::sync::Arc;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

/// One decision a [`ServiceGrant`] was asked: resource type, action, context tenant and mode.
pub type Decision = (String, String, Option<Uuid>, Option<TenantMode>);

/// One decision in full: a [`Decision`], then the `owner_tenant_id` and the resource id the
/// request named.
pub type Asked = (
    String,
    String,
    Option<Uuid>,
    Option<TenantMode>,
    Option<Uuid>,
    Option<Uuid>,
);

/// D-555, D-567: a policy that answers as the platform's decision point materializes a
/// `RootOnly` scope, at the tenant of the matching role assignment: `In([holds])` for a platform
/// service subject, and `In([home])` for any other subject, at its own tenant. A service subject
/// holds every `service_read` ([`Self::new`]) or only the `label:action` grants it is given
/// ([`Self::only`]); any other subject holds every grant. Every decision is recorded, also by a
/// decision point that cannot be reached ([`Self::unreachable`]), which then answers 503.
pub struct ServiceGrant {
    pub holds: Uuid,
    grants: Option<Vec<&'static str>>,
    reachable: bool,
    seen: parking_lot::Mutex<Vec<Asked>>,
}
impl ServiceGrant {
    /// A service subject holds every `service_read`, assigned at `holds` (D-555).
    pub fn new(holds: Uuid) -> Arc<Self> {
        Self::with(holds, None, true)
    }
    /// A service subject holds only `grants`, each `label:action` (`price:service_read`),
    /// assigned at `holds` (D-567).
    pub fn only(holds: Uuid, grants: &[&'static str]) -> Arc<Self> {
        Self::with(holds, Some(grants.to_vec()), true)
    }
    /// A decision point that records each decision and cannot answer it: 503 (D-497).
    pub fn unreachable(holds: Uuid) -> Arc<Self> {
        Self::with(holds, None, false)
    }
    fn with(holds: Uuid, grants: Option<Vec<&'static str>>, reachable: bool) -> Arc<Self> {
        Arc::new(Self {
            holds,
            grants,
            reachable,
            seen: parking_lot::Mutex::new(Vec::new()),
        })
    }
    /// Forget previous requests when testing another invocation against the same policy.
    pub fn clear(&self) {
        self.seen.lock().clear();
    }
    /// Every decision asked so far, in order: resource type, action, context tenant and mode.
    pub fn seen(&self) -> Vec<Decision> {
        self.asked()
            .into_iter()
            .map(|(rt, action, context, mode, _, _)| (rt, action, context, mode))
            .collect()
    }
    /// Every decision asked so far, in order and in full.
    pub fn asked(&self) -> Vec<Asked> {
        self.seen.lock().clone()
    }
}
#[async_trait::async_trait]
impl authz_resolver_sdk::AuthZResolverApi for ServiceGrant {
    async fn evaluate(
        &self,
        _: toolkit_security::PlatformSecurityContext,
        request: authz_resolver_sdk::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::EvaluationResponse, CanonicalError> {
        use authz_resolver_sdk::{
            Constraint, EvaluationResponse, EvaluationResponseContext, InPredicate, Predicate,
        };
        use toolkit_security::pep_properties::OWNER_TENANT_ID;
        let uuid_of = |value: Option<&serde_json::Value>| {
            value
                .and_then(serde_json::Value::as_str)
                .and_then(|s| s.parse::<Uuid>().ok())
        };
        let tc = request.context.tenant_context.clone();
        self.seen.lock().push((
            request.resource.resource_type.clone(),
            request.action.name.clone(),
            tc.as_ref().and_then(|tc| tc.root_id),
            tc.map(|tc| tc.mode),
            uuid_of(request.resource.properties.get(OWNER_TENANT_ID)),
            request.resource.id,
        ));
        if !self.reachable {
            return Err(CanonicalError::service_unavailable().create());
        }
        let service = request
            .subject
            .subject_type
            .as_deref()
            .is_some_and(|t| bss_pricing::authz::SERVICE_SUBJECT_TYPES.contains(&t));
        let (decision, anchor) = if service {
            let label = request
                .resource
                .resource_type
                .trim_start_matches("gts.cf.bss.pricing.")
                .trim_end_matches(".v1~");
            let grant = format!("{label}:{}", request.action.name);
            let held = match &self.grants {
                None => request.action.name == "service_read",
                Some(grants) => grants.contains(&grant.as_str()),
            };
            (held, self.holds)
        } else {
            let home = uuid_of(request.subject.properties.get("tenant_id"));
            (true, home.unwrap_or_default())
        };
        Ok(EvaluationResponse {
            decision,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        OWNER_TENANT_ID,
                        vec![anchor],
                    ))],
                }],
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

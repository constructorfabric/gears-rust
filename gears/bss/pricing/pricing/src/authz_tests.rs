//! The PEP gate asks the PDP for the caller's tenant only (D-523).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use authz_resolver_sdk::models::{
    EvaluationRequest, EvaluationResponse, EvaluationResponseContext, TenantMode,
};
use authz_resolver_sdk::{AuthZResolverApi, Constraint, InPredicate, PolicyEnforcer, Predicate};
use toolkit_canonical_errors::CanonicalError;
use toolkit_gts::gts_id;
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use uuid::Uuid;

use super::{
    OwnerTenant, ResourceRef, access_scope, actions, is_service_subject, labels, resource_types,
    service_access_scope,
};

/// Allows under `In([tenant])` and records the tenant mode of every request it is asked.
struct RecordingResolver {
    deny_at: Option<usize>,
    tenant: Uuid,
    modes: Mutex<Vec<Option<TenantMode>>>,
}

#[async_trait]
impl AuthZResolverApi for RecordingResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        self.modes
            .lock()
            .unwrap()
            .push(request.context.tenant_context.map(|tc| tc.mode));
        if self.deny_at == Some(self.modes.lock().unwrap().len()) {
            return Ok(EvaluationResponse {
                decision: false,
                context: EvaluationResponseContext {
                    constraints: Vec::new(),
                    deny_reason: Some(authz_resolver_sdk::DenyReason {
                        error_code: "NO_READ".to_owned(),
                        details: None,
                    }),
                },
            });
        }
        let mut predicates = vec![Predicate::In(InPredicate::new(
            pep_properties::OWNER_TENANT_ID,
            vec![self.tenant],
        ))];
        if let Some(id) = request.resource.id {
            predicates.push(Predicate::In(InPredicate::new(
                pep_properties::RESOURCE_ID,
                vec![id],
            )));
        }
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint { predicates }],
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        assert!(req.evaluations.len() <= 100);
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

fn ctx_for(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(tenant)
        .subject_type(gts_id!("cf.core.security.subject_user.v1~"))
        .token_scopes(vec!["*".to_owned()])
        .build()
        .expect("authed SecurityContext must build")
}

/// A collection read, a single-row read and a write each ask for `RootOnly`, so the PDP never
/// expands the subject's subtree into an `IN` list of its descendant tenants.
#[tokio::test]
async fn every_request_asks_for_the_callers_tenant_only() {
    let tenant = Uuid::now_v7();
    let resolver = Arc::new(RecordingResolver {
        deny_at: None,
        tenant,
        modes: Mutex::new(Vec::new()),
    });
    let enforcer = PolicyEnforcer::new(resolver.clone());
    let ctx = ctx_for(tenant);

    access_scope(
        &enforcer,
        &ctx,
        &resource_types::PRICE_BOOK,
        actions::READ,
        None,
        None,
    )
    .await
    .expect("the collection read is allowed");
    access_scope(
        &enforcer,
        &ctx,
        &resource_types::PRICE_BOOK,
        actions::READ,
        None,
        Some(ResourceRef(Uuid::now_v7())),
    )
    .await
    .expect("the single-row read is allowed");
    access_scope(
        &enforcer,
        &ctx,
        &resource_types::PRICE_BOOK,
        actions::AUTHOR,
        Some(OwnerTenant(tenant)),
        None,
    )
    .await
    .expect("the write into the caller's tenant is allowed");

    assert_eq!(
        *resolver.modes.lock().unwrap(),
        vec![Some(TenantMode::RootOnly); 3],
        "every PDP request names the caller's tenant only"
    );
}

/// D-526: the catalog is exactly the (label, action) pairs the doors enforce — twenty-two of them
/// (3 + 2 + 4 + 4 + 3 + 2 + 4; D-555 added acceptance `service_read`, D-567 plan and price
/// `service_read`).
#[test]
fn twenty_two_permissions_cover_exactly_the_enforced_pairs_and_inventory() {
    let all = crate::gts::permissions::all();
    assert_eq!(all.len(), 22);
    let actual = all
        .iter()
        .map(|p| (p.resource_type.as_str(), p.action.as_str()))
        .collect::<std::collections::BTreeSet<_>>();
    let expected = [
        (labels::PRICE_BOOK, actions::READ),
        (labels::PRICE_BOOK, actions::AUTHOR),
        (labels::PRICE_BOOK, actions::SUBMIT),
        (labels::PRICE_BOOK_ENTRY, actions::READ),
        (labels::PRICE_BOOK_ENTRY, actions::AUTHOR),
        (labels::PRICE, actions::READ),
        (labels::PRICE, actions::AUTHOR),
        (labels::PRICE, actions::SUBMIT),
        (labels::PRICE, actions::SERVICE_READ),
        (labels::PLAN, actions::READ),
        (labels::PLAN, actions::AUTHOR),
        (labels::PLAN, actions::SUBMIT),
        (labels::PLAN, actions::SERVICE_READ),
        (labels::APPROVAL_UNIT, actions::READ),
        (labels::APPROVAL_UNIT, actions::APPROVE),
        (labels::APPROVAL_UNIT, actions::SUBMIT),
        (labels::CONFIG, actions::READ),
        (labels::CONFIG, actions::SETTINGS),
        (labels::ACCEPTANCE, actions::CREATE),
        (labels::ACCEPTANCE, actions::HOLD),
        (labels::ACCEPTANCE, actions::READ),
        (labels::ACCEPTANCE, actions::SERVICE_READ),
    ]
    .into_iter()
    .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        expected.len(),
        22,
        "the expectation itself names twenty-two pairs"
    );
    assert_eq!(actual, expected);
    let prefix = gts_id!("cf.toolkit.authz.permission.v1~");
    // The crate's own collector: what `gts_publication(crates = [crate])` publishes.
    let declared = crate::gts_declarations()
        .into_iter()
        .filter(|(id, _)| id.starts_with(&format!("{prefix}cf.bss.pricing.")))
        .collect::<Vec<_>>();
    assert_eq!(declared.len(), 22);
    for p in all {
        let id = p.id.to_string();
        let (_, json) = declared
            .iter()
            .find(|(declared, _)| *declared == id)
            .unwrap();
        let document: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(document, serde_json::to_value(p).unwrap());
    }
}

/// The context tenant and tenant mode one PDP request named.
type SeenContext = (Option<Uuid>, Option<TenantMode>);

/// Allows under `In([allowed])` and records the context tenant and mode of every request.
struct ContextResolver {
    allowed: Uuid,
    seen: Mutex<Vec<SeenContext>>,
}

#[async_trait]
impl AuthZResolverApi for ContextResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let tc = request.context.tenant_context;
        self.seen
            .lock()
            .unwrap()
            .push((tc.as_ref().and_then(|tc| tc.root_id), tc.map(|tc| tc.mode)));
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        pep_properties::OWNER_TENANT_ID,
                        vec![self.allowed],
                    ))],
                }],
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

fn service_ctx(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(tenant)
        .subject_type(gts_id!("cf.core.security.subject_service.v1~"))
        .token_scopes(vec!["*".to_owned()])
        .build()
        .expect("authed SecurityContext must build")
}

/// D-555: the service read names the catalog tenant as the decision's context tenant, under
/// `RootOnly`, so a principal homed elsewhere (the platform root) is decided in the catalog.
#[tokio::test]
async fn the_service_read_is_decided_in_the_catalog_tenant() {
    let catalog = Uuid::now_v7();
    let resolver = Arc::new(ContextResolver {
        allowed: catalog,
        seen: Mutex::new(Vec::new()),
    });
    let enforcer = PolicyEnforcer::new(resolver.clone());
    let root = Uuid::now_v7();

    service_access_scope(
        &enforcer,
        &service_ctx(root),
        &resource_types::ACCEPTANCE,
        actions::SERVICE_READ,
        OwnerTenant(catalog),
        Some(ResourceRef(Uuid::now_v7())),
    )
    .await
    .expect("the catalog's own scope admits the read");

    assert_eq!(
        *resolver.seen.lock().unwrap(),
        vec![(Some(catalog), Some(TenantMode::RootOnly))],
        "the decision is asked in the catalog tenant only"
    );
}

/// D-555: a scope that does not hold the catalog tenant is refused, as a write's that does not
/// hold its target is (single target).
#[tokio::test]
async fn a_service_read_scope_without_the_catalog_is_refused() {
    let catalog = Uuid::now_v7();
    let resolver = Arc::new(ContextResolver {
        allowed: Uuid::now_v7(),
        seen: Mutex::new(Vec::new()),
    });
    let enforcer = PolicyEnforcer::new(resolver);

    let refused = service_access_scope(
        &enforcer,
        &service_ctx(Uuid::now_v7()),
        &resource_types::ACCEPTANCE,
        actions::SERVICE_READ,
        OwnerTenant(catalog),
        Some(ResourceRef(Uuid::now_v7())),
    )
    .await;

    assert!(
        matches!(refused, Err(super::AuthzError::Denied(_))),
        "{refused:?}"
    );
}

/// D-555: both spellings of the platform service subject type are service subjects; a user is
/// not.
#[test]
fn service_subjects_are_the_two_platform_service_types() {
    let tenant = Uuid::now_v7();
    assert!(is_service_subject(&service_ctx(tenant)));
    let pre_rename = SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(tenant)
        .subject_type(gts_id!("cf.core.security.subject_service_principal.v1~"))
        .build()
        .expect("authed SecurityContext must build");
    assert!(is_service_subject(&pre_rename));
    assert!(!is_service_subject(&ctx_for(tenant)));
}

/// The resolver's default request limit is below the decoder's hard cap.
#[tokio::test]
async fn a_large_basket_keeps_each_scope_and_checks_the_owner() {
    let tenant = Uuid::now_v7();
    let resolver = Arc::new(RecordingResolver {
        deny_at: None,
        tenant,
        modes: Mutex::default(),
    });
    let enforcer = PolicyEnforcer::new(resolver.clone());
    let ids: Vec<_> = (0..201).map(|_| Uuid::now_v7()).collect();
    let ctx = ctx_for(tenant);
    let scopes = super::access_scopes(
        &enforcer,
        &ctx,
        &resource_types::PRICE,
        actions::READ,
        OwnerTenant(tenant),
        &ids,
        crate::config::CommercialReads::default().pdp_batch_size,
    )
    .await
    .unwrap();
    assert_eq!(scopes.len(), ids.len());
    for (id, scope) in ids.iter().zip(scopes) {
        assert!(scope.contains_uuid(pep_properties::RESOURCE_ID, *id));
    }
    assert_eq!(resolver.modes.lock().unwrap().len(), ids.len());
    assert!(matches!(
        super::access_scopes(
            &enforcer,
            &ctx,
            &resource_types::PRICE,
            actions::READ,
            OwnerTenant(Uuid::now_v7()),
            &ids,
            std::num::NonZeroUsize::new(8).unwrap()
        )
        .await,
        Err(super::AuthzError::Denied(_))
    ));
    // The smaller deployment limit bounds the work done before the first
    // batch reveals the tenant mismatch.
    assert_eq!(resolver.modes.lock().unwrap().len(), ids.len() + 8);
}

/// Single and batch decisions use the same conversion. A malformed decision
/// cannot be repaired by retrying against a healthy resolver.
#[test]
fn evaluation_errors_keep_the_sdk_availability_boundary() {
    let ctx = ctx_for(Uuid::now_v7());
    let classify = |error| {
        super::enforcer_failure(
            &ctx,
            &resource_types::PRICE,
            actions::READ,
            None,
            None,
            &authz_resolver_sdk::EnforcerError::EvaluationFailed(error),
        )
    };
    assert!(matches!(
        classify(CanonicalError::internal("malformed batch").create()),
        super::AuthzError::Internal(_)
    ));
    assert!(matches!(
        classify(CanonicalError::service_unavailable().create()),
        super::AuthzError::Unavailable(_)
    ));
}

/// A positive prefix cannot grant access to a partially denied basket.
#[tokio::test]
async fn a_denied_id_refuses_the_entire_batch() {
    let tenant = Uuid::now_v7();
    let resolver = Arc::new(RecordingResolver {
        deny_at: Some(102),
        tenant,
        modes: Mutex::default(),
    });
    let enforcer = PolicyEnforcer::new(resolver);
    let ids: Vec<_> = (0..103).map(|_| Uuid::now_v7()).collect();
    let result = super::access_scopes(
        &enforcer,
        &ctx_for(tenant),
        &resource_types::PRICE,
        actions::READ,
        OwnerTenant(tenant),
        &ids,
        crate::config::CommercialReads::default().pdp_batch_size,
    )
    .await;
    assert!(matches!(result, Err(super::AuthzError::Denied(d)) if d.resource_id == Some(ids[101])));
}

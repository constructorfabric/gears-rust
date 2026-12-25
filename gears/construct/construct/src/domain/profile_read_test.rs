//! The profile read over stub policy services, stored facts a test gives, and
//! subject settings in an in-memory database.

use std::sync::Arc;

use async_trait::async_trait;
use authz_resolver_sdk::AuthZResolverApi;
use authz_resolver_sdk::constraints::{
    Constraint, InPredicate, InTenantSubtreePredicate, Predicate,
};
use authz_resolver_sdk::models::{
    DenyReason, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use serde_json::json;
use time::OffsetDateTime;
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::plan::NodeKey;
use crate::domain::profile::{Category, FactCount, FullProfile};
use crate::domain::profile_read::{
    CATEGORY_PROPERTY, CategoryCheck, OriginKind, ProfileView, StoredFact, StoredProfiles,
};
use crate::domain::subject_settings::{SubjectKey, SubjectSettings};
use crate::test_support::{
    AllowResolver, DenyResolver, ErroringResolver, FixedFacts, MemoryReviews,
    OwnTenantOnlyResolver, RecordingProfileEvents, RecordingResolver, inmem_db, profile_service,
    profile_service_over, profile_service_reviewed, seed_subject_settings,
};

fn fact(category: Category, property: &str, value: serde_json::Value) -> StoredFact {
    StoredFact {
        node_key: NodeKey(format!("construct:{}", Uuid::new_v4())),
        category,
        property: property.to_owned(),
        value,
        owner: None,
        learned: Vec::new(),
        sources: crate::domain::profile_read::Sources::default(),
        origin: OriginKind::Connector,
        stored_at: OffsetDateTime::UNIX_EPOCH,
        produced_at: None,
    }
}

fn facts() -> Vec<StoredFact> {
    vec![
        fact(Category::PROJECT, "project", json!({ "name": "Rust" })),
        fact(Category::ME, "full_name", json!("Ada Lovelace")),
        fact(Category::PROJECT, "project", json!({ "name": "Go" })),
    ]
}

fn caller_in(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(tenant)
        .build()
        .unwrap()
}

/// The subject itself, logged in to `tenant`.
fn subject_in(tenant: Uuid, subject: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(subject)
        .subject_tenant_id(tenant)
        .build()
        .unwrap()
}

fn kinds(view: &ProfileView) -> Vec<(Category, usize)> {
    view.categories
        .iter()
        .map(|group| (group.category, group.facts.len()))
        .collect()
}

/// The tenant a request is about: the context tenant, else the caller's.
fn tenant_of(request: &EvaluationRequest) -> Uuid {
    request
        .context
        .tenant_context
        .as_ref()
        .and_then(|tc| tc.root_id)
        .or_else(|| {
            request
                .subject
                .properties
                .get("tenant_id")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok())
        })
        .unwrap_or_else(Uuid::nil)
}

fn allowed(predicates: Vec<Predicate>) -> EvaluationResponse {
    EvaluationResponse {
        decision: true,
        context: EvaluationResponseContext {
            constraints: vec![Constraint { predicates }],
            ..Default::default()
        },
    }
}

/// Allows the read, naming the readable categories in its scope.
struct CategoryResolver(&'static [&'static str]);

#[async_trait]
impl AuthZResolverApi for CategoryResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(allowed(vec![
            Predicate::In(InPredicate::new(
                pep_properties::OWNER_TENANT_ID,
                [tenant_of(&request)],
            )),
            Predicate::In(InPredicate::new(
                CATEGORY_PROPERTY,
                self.0.iter().map(|c| (*c).to_owned()),
            )),
        ]))
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Decides each request on its own: allows a request without a category, and
/// one for a category it lists; denies the rest.
struct PerCategoryResolver(&'static [&'static str]);

#[async_trait]
impl AuthZResolverApi for PerCategoryResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let category = request
            .resource
            .properties
            .get(CATEGORY_PROPERTY)
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        if let Some(category) = category
            && !self.0.contains(&category.as_str())
        {
            return Ok(EvaluationResponse {
                decision: false,
                context: EvaluationResponseContext::default(),
            });
        }
        Ok(allowed(vec![Predicate::In(InPredicate::new(
            pep_properties::OWNER_TENANT_ID,
            [tenant_of(&request)],
        ))]))
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

#[tokio::test]
async fn a_caller_the_platform_lets_act_for_the_subject_reads_its_facts_by_category() {
    let db = inmem_db().await;
    let events = Arc::new(RecordingProfileEvents::default());
    let service = profile_service(
        &db,
        Arc::new(AllowResolver),
        facts(),
        Arc::clone(&events),
        CategoryCheck::OneCall,
    );
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let caller = caller_in(tenant);

    let view = service.read(&caller, None, subject).await.unwrap();

    assert_eq!(view.subject_id, subject);
    assert_eq!(
        kinds(&view),
        [(Category::ME, 1), (Category::PROJECT, 2)],
        "in category order, only categories with facts"
    );
    let event = &events.taken()[0];
    assert_eq!(
        (event.tenant_id, event.subject_id, event.caller),
        (tenant, subject, caller.subject_id())
    );
    assert_eq!(event.categories, [Category::ME, Category::PROJECT]);
    assert_eq!(
        event.granted,
        Category::all(crate::domain::profile::profile_schema()),
        "the grant, also the categories without facts"
    );
    assert!(event.served);
}

#[tokio::test]
async fn a_fact_under_an_open_review_request_is_not_served() {
    let db = inmem_db().await;
    let stored = facts();
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let reviews = Arc::new(MemoryReviews::default());
    let flagged = stored
        .iter()
        .find(|fact| fact.category == Category::ME)
        .unwrap();
    reviews.open_on(
        SubjectKey {
            tenant_id: tenant,
            subject_id: subject,
        },
        flagged,
    );
    let service = profile_service_reviewed(
        &db,
        Arc::new(AllowResolver),
        Arc::new(FixedFacts::new(stored)),
        Uuid::new_v4(),
        Arc::default(),
        CategoryCheck::OneCall,
        reviews,
    );

    let view = service
        .read(&caller_in(tenant), None, subject)
        .await
        .unwrap();

    assert_eq!(
        kinds(&view),
        [(Category::PROJECT, 2)],
        "the identity under review is left out, its category with it"
    );
}

#[tokio::test]
async fn a_read_whose_facts_under_review_cannot_be_read_fails_instead_of_serving_them() {
    let db = inmem_db().await;
    let reviews = Arc::new(MemoryReviews::default());
    reviews
        .down
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let service = profile_service_reviewed(
        &db,
        Arc::new(AllowResolver),
        Arc::new(FixedFacts::new(facts())),
        Uuid::new_v4(),
        Arc::default(),
        CategoryCheck::OneCall,
        reviews,
    );

    let read = service
        .read(&caller_in(Uuid::new_v4()), None, Uuid::new_v4())
        .await;

    assert!(matches!(read, Err(DomainError::Unavailable(_))), "{read:?}");
}

#[tokio::test]
async fn a_caller_the_platform_refuses_does_not_see_the_subject_and_nothing_is_read() {
    let db = inmem_db().await;
    let events = Arc::new(RecordingProfileEvents::default());
    let service = profile_service(
        &db,
        Arc::new(DenyResolver),
        facts(),
        Arc::clone(&events),
        CategoryCheck::OneCall,
    );

    let result = service
        .read(&caller_in(Uuid::new_v4()), None, Uuid::new_v4())
        .await;

    assert!(
        matches!(result, Err(DomainError::NotVisible(_))),
        "{result:?}"
    );
    assert!(
        events.taken().is_empty(),
        "no read event for a refused read"
    );
}

#[tokio::test]
async fn a_named_tenant_the_scope_does_not_reach_is_not_visible() {
    let db = inmem_db().await;
    let service = profile_service(
        &db,
        Arc::new(OwnTenantOnlyResolver),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );
    let caller = caller_in(Uuid::new_v4());

    let result = service
        .read(&caller, Some(Uuid::new_v4()), Uuid::new_v4())
        .await;

    assert!(
        matches!(result, Err(DomainError::NotVisible(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn the_policy_service_is_asked_about_the_named_tenant_or_the_callers_own() {
    let db = inmem_db().await;
    let resolver = Arc::new(RecordingResolver::default());
    let service = profile_service(
        &db,
        Arc::clone(&resolver) as Arc<dyn AuthZResolverApi>,
        Vec::new(),
        Arc::default(),
        CategoryCheck::OneCall,
    );
    let (own, named) = (Uuid::new_v4(), Uuid::new_v4());
    let caller = caller_in(own);

    service.read(&caller, None, Uuid::new_v4()).await.unwrap();
    service
        .read(&caller, Some(named), Uuid::new_v4())
        .await
        .unwrap();

    let asked: Vec<_> = resolver
        .asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(resource, ..)| resource == crate::domain::profile_read::PROFILE_TYPE)
        .map(|(_, action, context, owner)| (action.clone(), *context, owner.clone()))
        .collect();
    assert_eq!(
        asked,
        [
            ("read".to_owned(), Some(own), Some(own.to_string())),
            ("read".to_owned(), Some(named), Some(named.to_string())),
        ]
    );
}

#[tokio::test]
async fn a_category_the_scope_leaves_out_is_not_listed() {
    let db = inmem_db().await;
    let events = Arc::new(RecordingProfileEvents::default());
    let service = profile_service(
        &db,
        Arc::new(CategoryResolver(&["project"])),
        facts(),
        Arc::clone(&events),
        CategoryCheck::OneCall,
    );

    let subject = Uuid::new_v4();
    let view = service
        .read(&subject_in(Uuid::new_v4(), subject), None, subject)
        .await
        .unwrap();

    assert_eq!(kinds(&view), [(Category::PROJECT, 2)]);
    let event = &events.taken()[0];
    assert_eq!(event.categories, [Category::PROJECT]);
    assert_eq!(event.granted, [Category::PROJECT]);
}

#[tokio::test]
async fn per_category_the_policy_service_is_asked_for_each_category() {
    let db = inmem_db().await;
    let service = profile_service(
        &db,
        Arc::new(PerCategoryResolver(&["me"])),
        facts(),
        Arc::default(),
        CategoryCheck::PerCategory,
    );
    let subject = Uuid::new_v4();

    let view = service
        .read(&subject_in(Uuid::new_v4(), subject), None, subject)
        .await
        .unwrap();

    assert_eq!(kinds(&view), [(Category::ME, 1)]);
}

#[tokio::test]
async fn nothing_is_served_while_personalization_is_off_or_an_erasure_is_under_way() {
    for settings in [
        SubjectSettings {
            personalization_enabled: false,
            erasure_in_progress: false,
        },
        SubjectSettings {
            personalization_enabled: true,
            erasure_in_progress: true,
        },
    ] {
        let db = inmem_db().await;
        let events = Arc::new(RecordingProfileEvents::default());
        let service = profile_service(
            &db,
            Arc::new(AllowResolver),
            facts(),
            Arc::clone(&events),
            CategoryCheck::OneCall,
        );
        let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
        seed_subject_settings(
            &db,
            SubjectKey {
                tenant_id: tenant,
                subject_id: subject,
            },
            settings,
        )
        .await;

        let view = service
            .read(&caller_in(tenant), None, subject)
            .await
            .unwrap();

        assert!(view.categories.is_empty(), "{settings:?}");
        assert_eq!(events.taken().len(), 1, "the read is still an event");
        let event = &events.taken()[0];
        assert!(event.categories.is_empty());
        assert!(!event.served, "{settings:?}");
        assert!(event.granted.is_empty(), "not asked when nothing is served");
    }
}

/// Allows the read with exactly the constraints a test gives.
struct FixedScope(Vec<Vec<Predicate>>);

#[async_trait]
impl AuthZResolverApi for FixedScope {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        _request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: self
                    .0
                    .iter()
                    .map(|predicates| Constraint {
                        predicates: predicates.clone(),
                    })
                    .collect(),
                ..Default::default()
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

fn tenant_is(tenant: Uuid) -> Predicate {
    Predicate::In(InPredicate::new(pep_properties::OWNER_TENANT_ID, [tenant]))
}

fn subject_is(subject: Uuid) -> Predicate {
    Predicate::In(InPredicate::new(pep_properties::RESOURCE_ID, [subject]))
}

fn category_is(category: &str) -> Predicate {
    Predicate::In(InPredicate::new(CATEGORY_PROPERTY, [category.to_owned()]))
}

#[tokio::test]
async fn a_tenant_and_a_subject_from_two_different_constraints_do_not_make_a_grant() {
    let db = inmem_db().await;
    let (tenant, other_tenant) = (Uuid::new_v4(), Uuid::new_v4());
    let (subject_in_tenant, subject_elsewhere) = (Uuid::new_v4(), Uuid::new_v4());
    // In `tenant` only `subject_in_tenant`; `subject_elsewhere` only in `other_tenant`.
    let resolver = FixedScope(vec![
        vec![tenant_is(tenant), subject_is(subject_in_tenant)],
        vec![tenant_is(other_tenant), subject_is(subject_elsewhere)],
    ]);
    let service = profile_service(
        &db,
        Arc::new(resolver),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );
    let caller = caller_in(tenant);

    let mixed = service.read(&caller, Some(tenant), subject_elsewhere).await;
    let granted = service.read(&caller, Some(tenant), subject_in_tenant).await;

    assert!(
        matches!(mixed, Err(DomainError::NotVisible(_))),
        "{mixed:?}"
    );
    assert!(granted.is_ok(), "{granted:?}");
}

#[tokio::test]
async fn a_constraint_that_names_no_tenant_grants_nothing() {
    let db = inmem_db().await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let read_under = |constraint: Vec<Predicate>| {
        let service = profile_service(
            &db,
            Arc::new(FixedScope(vec![constraint])),
            facts(),
            Arc::default(),
            CategoryCheck::OneCall,
        );
        async move {
            service
                .read(&caller_in(tenant), Some(tenant), subject)
                .await
        }
    };

    let categories_only = read_under(vec![category_is("project")]).await;
    let subject_only = read_under(vec![subject_is(subject)]).await;
    let with_the_tenant = read_under(vec![tenant_is(tenant), category_is("project")]).await;

    for refused in [categories_only, subject_only] {
        assert!(
            matches!(refused, Err(DomainError::NotVisible(_))),
            "{refused:?}"
        );
    }
    assert!(with_the_tenant.is_ok(), "{with_the_tenant:?}");
}

#[tokio::test]
async fn categories_come_only_from_the_constraints_that_reach_the_subject() {
    let db = inmem_db().await;
    let (tenant, other_tenant, subject) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let resolver = FixedScope(vec![
        vec![tenant_is(tenant), category_is("project")],
        vec![tenant_is(other_tenant), category_is("me")],
    ]);
    let service = profile_service(
        &db,
        Arc::new(resolver),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );

    let view = service
        .read(&subject_in(tenant, subject), Some(tenant), subject)
        .await
        .unwrap();

    assert_eq!(
        kinds(&view),
        [(Category::PROJECT, 2)],
        "identity is granted only elsewhere"
    );
}

#[tokio::test]
async fn a_scope_that_names_another_subject_does_not_reach_this_one() {
    let db = inmem_db().await;
    let tenant = Uuid::new_v4();
    let resolver = FixedScope(vec![vec![tenant_is(tenant), subject_is(Uuid::new_v4())]]);
    let events = Arc::new(RecordingProfileEvents::default());
    let service = profile_service(
        &db,
        Arc::new(resolver),
        facts(),
        Arc::clone(&events),
        CategoryCheck::OneCall,
    );

    let result = service.read(&caller_in(tenant), None, Uuid::new_v4()).await;

    assert!(
        matches!(result, Err(DomainError::NotVisible(_))),
        "{result:?}"
    );
    assert!(events.taken().is_empty());
}

/// Allows the read, but fails the policy call for one category.
struct FailsForCategory(&'static str);

#[async_trait]
impl AuthZResolverApi for FailsForCategory {
    async fn evaluate(
        &self,
        ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let category = request
            .resource
            .properties
            .get(CATEGORY_PROPERTY)
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        if category.as_deref() == Some(self.0) {
            return Err(CanonicalError::service_unavailable().create());
        }
        PerCategoryResolver(&["me", "product", "project", "team"])
            .evaluate(ctx, request)
            .await
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

#[tokio::test]
async fn per_category_a_failed_policy_call_fails_the_read_instead_of_hiding_the_category() {
    let db = inmem_db().await;
    let service = profile_service(
        &db,
        Arc::new(FailsForCategory("product")),
        facts(),
        Arc::default(),
        CategoryCheck::PerCategory,
    );
    let subject = Uuid::new_v4();

    let result = service
        .read(&subject_in(Uuid::new_v4(), subject), None, subject)
        .await;

    assert!(
        matches!(result, Err(DomainError::Unavailable(_))),
        "a partial profile must not be served: {result:?}"
    );
}

#[tokio::test]
async fn the_facts_are_read_as_the_processing_identity_for_the_subject_and_tenant_asked() {
    let db = inmem_db().await;
    let profiles = Arc::new(FixedFacts::new(facts()));
    let identity = Uuid::new_v4();
    let service = profile_service_over(
        &db,
        Arc::new(AllowResolver),
        Arc::clone(&profiles) as _,
        identity,
        Arc::default(),
        CategoryCheck::OneCall,
    );
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());

    service
        .read(&caller_in(Uuid::new_v4()), Some(tenant), subject)
        .await
        .unwrap();

    let calls = profiles.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        [(
            identity,
            SubjectKey {
                tenant_id: tenant,
                subject_id: subject
            }
        )]
    );
}

/// Allows every request with only a clamp to the tenant it is about, as the
/// static policy plugin does.
struct TenantClampOnly;

#[async_trait]
impl AuthZResolverApi for TenantClampOnly {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(allowed(vec![tenant_is(tenant_of(&request))]))
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

#[tokio::test]
async fn a_tenant_answer_lets_the_caller_read_every_subject_in_that_tenant() {
    let db = inmem_db().await;
    let service = profile_service(
        &db,
        Arc::new(TenantClampOnly),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());

    // Reading profiles is a permission of its own: whoever the platform
    // grants it in the tenant reads any subject there, the subject itself
    // and an application acting for it alike.
    for (who, caller) in [
        ("the subject", subject_in(tenant, subject)),
        ("an application", caller_in(tenant)),
    ] {
        let view = service.read(&caller, None, subject).await.unwrap();
        assert_eq!(
            kinds(&view),
            [(Category::ME, 1), (Category::PROJECT, 2)],
            "{who}"
        );
    }
}

#[tokio::test]
async fn another_caller_reads_on_a_constraint_that_names_the_subject() {
    let db = inmem_db().await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let service = profile_service(
        &db,
        Arc::new(FixedScope(vec![vec![
            tenant_is(tenant),
            subject_is(subject),
        ]])),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );

    let view = service
        .read(&caller_in(Uuid::new_v4()), Some(tenant), subject)
        .await
        .unwrap();

    assert_eq!(kinds(&view), [(Category::ME, 1), (Category::PROJECT, 2)]);
}

#[tokio::test]
async fn a_filter_construct_cannot_decide_or_does_not_know_grants_nothing() {
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    for (what, predicate) in [
        (
            "a tenant subtree",
            Predicate::InTenantSubtree(InTenantSubtreePredicate::new(
                pep_properties::OWNER_TENANT_ID,
                tenant,
            )),
        ),
        (
            "an owner",
            Predicate::In(InPredicate::new(pep_properties::OWNER_ID, [subject])),
        ),
    ] {
        let db = inmem_db().await;
        let service = profile_service(
            &db,
            Arc::new(FixedScope(vec![vec![
                tenant_is(tenant),
                subject_is(subject),
                predicate,
            ]])),
            facts(),
            Arc::default(),
            CategoryCheck::OneCall,
        );

        let result = service
            .read(&subject_in(tenant, subject), None, subject)
            .await;

        assert!(
            matches!(result, Err(DomainError::NotVisible(_))),
            "{what}: {result:?}"
        );
    }
}

#[tokio::test]
async fn two_category_filters_in_one_constraint_grant_only_their_overlap() {
    let db = inmem_db().await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let service = profile_service(
        &db,
        Arc::new(FixedScope(vec![vec![
            tenant_is(tenant),
            Predicate::In(InPredicate::new(
                CATEGORY_PROPERTY,
                ["project".to_owned(), "me".to_owned()],
            )),
            category_is("project"),
        ]])),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );

    let view = service
        .read(&subject_in(tenant, subject), None, subject)
        .await
        .unwrap();

    assert_eq!(kinds(&view), [(Category::PROJECT, 2)]);
}

#[tokio::test]
async fn a_policy_service_that_fails_is_unavailable_and_an_answer_that_cannot_be_compiled_is_not_visible()
 {
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let db = inmem_db().await;
    let failing = profile_service(
        &db,
        Arc::new(ErroringResolver(|| {
            CanonicalError::service_unavailable().create()
        })),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );
    // Allowed, but with no constraint where the read requires one.
    let uncompilable = profile_service(
        &db,
        Arc::new(FixedScope(Vec::new())),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );
    let caller = subject_in(tenant, subject);

    let failed = failing.read(&caller, None, subject).await;
    let refused = uncompilable.read(&caller, None, subject).await;

    assert!(
        matches!(failed, Err(DomainError::Unavailable(_))),
        "{failed:?}"
    );
    assert!(
        matches!(refused, Err(DomainError::NotVisible(_))),
        "{refused:?}"
    );
}

/// Allows every category but one, whose answer has no constraint where the
/// read requires one.
struct UncompilableFor(&'static str);

#[async_trait]
impl AuthZResolverApi for UncompilableFor {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let category = request
            .resource
            .properties
            .get(CATEGORY_PROPERTY)
            .and_then(|v| v.as_str());
        if category == Some(self.0) {
            return Ok(EvaluationResponse {
                decision: true,
                context: EvaluationResponseContext::default(),
            });
        }
        Ok(allowed(vec![tenant_is(tenant_of(&request))]))
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

#[tracing_test::traced_test]
#[tokio::test]
async fn per_category_an_answer_that_cannot_be_compiled_hides_its_category() {
    let db = inmem_db().await;
    let service = profile_service(
        &db,
        Arc::new(UncompilableFor("project")),
        facts(),
        Arc::default(),
        CategoryCheck::PerCategory,
    );
    let subject = Uuid::new_v4();

    let view = service
        .read(&subject_in(Uuid::new_v4(), subject), None, subject)
        .await
        .unwrap();

    assert_eq!(kinds(&view), [(Category::ME, 1)]);
    assert!(
        logs_contain("cannot be compiled"),
        "a plugin defect is said where an operator looks"
    );
}

/// Denies every request with a reason.
struct DenyWithReason;

#[async_trait]
impl AuthZResolverApi for DenyWithReason {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        _request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(EvaluationResponse {
            decision: false,
            context: EvaluationResponseContext {
                deny_reason: Some(DenyReason {
                    error_code: "not_a_delegate".to_owned(),
                    details: Some("no delegation on file".to_owned()),
                }),
                ..Default::default()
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

#[tokio::test]
async fn the_platforms_reason_for_a_refusal_is_kept_for_the_log() {
    let db = inmem_db().await;
    let service = profile_service(
        &db,
        Arc::new(DenyWithReason),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );

    let result = service
        .read(&caller_in(Uuid::new_v4()), None, Uuid::new_v4())
        .await;

    let Err(DomainError::NotVisible(reason)) = result else {
        panic!("not visible, got {result:?}");
    };
    assert!(reason.contains("not_a_delegate"), "{reason}");
    assert!(reason.contains("no delegation on file"), "{reason}");
}

/// Stored facts past what one read takes.
struct FullProfileStore;

#[async_trait]
impl StoredProfiles for FullProfileStore {
    async fn stored(
        &self,
        _ctx: &SecurityContext,
        key: SubjectKey,
    ) -> Result<Vec<StoredFact>, DomainError> {
        Err(DomainError::ProfileFull(FullProfile {
            subject: key,
            facts: FactCount::AtLeast(1000),
            limit: 999,
        }))
    }
}

/// Nothing readable, but facts kept that no kind of the schema names.
struct OnlyUnshownFacts;

#[async_trait]
impl StoredProfiles for OnlyUnshownFacts {
    async fn stored(
        &self,
        _ctx: &SecurityContext,
        _key: SubjectKey,
    ) -> Result<Vec<StoredFact>, DomainError> {
        Ok(Vec::new())
    }

    async fn unshown(
        &self,
        _ctx: &SecurityContext,
        _key: SubjectKey,
    ) -> Result<usize, DomainError> {
        Ok(3)
    }
}

#[tokio::test]
async fn a_profile_of_only_facts_that_cannot_be_shown_says_so_instead_of_looking_empty() {
    let db = inmem_db().await;
    let service = profile_service_over(
        &db,
        Arc::new(AllowResolver),
        Arc::new(OnlyUnshownFacts),
        Uuid::new_v4(),
        Arc::default(),
        CategoryCheck::OneCall,
    );

    let view = service
        .read(&caller_in(Uuid::new_v4()), None, Uuid::new_v4())
        .await
        .unwrap();

    assert!(view.categories.is_empty());
    assert_eq!(view.unshown, 3);
}

#[tokio::test]
async fn a_profile_too_large_to_read_is_the_gears_own_failure_not_a_precondition() {
    let db = inmem_db().await;
    let service = profile_service_over(
        &db,
        Arc::new(AllowResolver),
        Arc::new(FullProfileStore),
        Uuid::new_v4(),
        Arc::default(),
        CategoryCheck::OneCall,
    );

    let result = service
        .read(&caller_in(Uuid::new_v4()), None, Uuid::new_v4())
        .await;

    assert!(
        matches!(result, Err(DomainError::Internal(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_category_the_platform_names_that_construct_does_not_know_grants_nothing() {
    let db = inmem_db().await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let service = profile_service(
        &db,
        Arc::new(FixedScope(vec![vec![
            tenant_is(tenant),
            category_is("skills"),
        ]])),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    );

    let view = service
        .read(&caller_in(tenant), Some(tenant), subject)
        .await
        .unwrap();

    assert!(
        view.categories.is_empty(),
        "`skills` is no category, so nothing is readable: {view:?}"
    );
}

/// Allows the profile with a tenant clamp, but answers each category with an
/// allow that does not grant it: a constraint naming another subject, or
/// another category.
struct CategoriesElsewhere {
    other_category: bool,
}

#[async_trait]
impl AuthZResolverApi for CategoriesElsewhere {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let tenant = tenant_of(&request);
        let Some(asked) = request
            .resource
            .properties
            .get(CATEGORY_PROPERTY)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
        else {
            return Ok(allowed(vec![tenant_is(tenant)]));
        };
        Ok(allowed(if self.other_category {
            let other = if asked == "project" {
                "product"
            } else {
                "project"
            };
            vec![tenant_is(tenant), category_is(other)]
        } else {
            vec![tenant_is(tenant), subject_is(Uuid::new_v4())]
        }))
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

#[tokio::test]
async fn per_category_an_allow_that_does_not_reach_the_category_hides_it() {
    for other_category in [false, true] {
        let db = inmem_db().await;
        let service = profile_service(
            &db,
            Arc::new(CategoriesElsewhere { other_category }),
            facts(),
            Arc::default(),
            CategoryCheck::PerCategory,
        );
        let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());

        let view = service
            .read(&caller_in(tenant), Some(tenant), subject)
            .await
            .unwrap();

        assert!(
            view.categories.is_empty(),
            "other_category={other_category}: {view:?}"
        );
    }
}

#[tokio::test]
async fn a_fact_stored_before_the_tenants_retention_period_is_not_served() {
    use std::num::NonZeroU32;

    use crate::config::RetentionConfig;
    use crate::infra::retention_periods::ConfigRetentionPeriods;

    let db = inmem_db().await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let now = OffsetDateTime::now_utc();
    let mut old = fact(Category::PROJECT, "project", json!({ "name": "COBOL" }));
    old.stored_at = now - time::Duration::days(31);
    let mut new = fact(Category::PROJECT, "project", json!({ "name": "Rust" }));
    new.stored_at = now - time::Duration::days(29);
    let service = profile_service(
        &db,
        Arc::new(AllowResolver),
        vec![old, new.clone()],
        Arc::default(),
        CategoryCheck::OneCall,
    )
    .with_retention(Arc::new(ConfigRetentionPeriods::new(RetentionConfig {
        default_days: None,
        tenants: [(tenant, NonZeroU32::new(30).unwrap())].into(),
    })));

    let view = service
        .read(&caller_in(tenant), None, subject)
        .await
        .unwrap();

    let [skills] = view.categories.as_slice() else {
        panic!("one category, got {view:?}");
    };
    assert_eq!(
        skills.facts.iter().map(|f| &f.node_key).collect::<Vec<_>>(),
        [&new.node_key],
        "the fact past the period is not served, also before retention removes it"
    );

    let elsewhere = service
        .read(&caller_in(Uuid::new_v4()), None, subject)
        .await
        .unwrap();
    assert_eq!(
        elsewhere
            .categories
            .iter()
            .map(|g| g.facts.len())
            .sum::<usize>(),
        2,
        "a tenant without a period keeps everything"
    );
}

/// Retention periods that give every tenant `.0`.
struct EveryTenant(std::time::Duration);

#[async_trait]
impl crate::domain::deletion::RetentionPeriods for EveryTenant {
    async fn period(&self, _tenant_id: Uuid) -> Result<Option<std::time::Duration>, DomainError> {
        Ok(Some(self.0))
    }

    fn listed(&self) -> std::collections::BTreeSet<Uuid> {
        std::collections::BTreeSet::new()
    }

    fn has_default(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn a_period_reaching_before_the_earliest_time_hides_nothing() {
    let db = inmem_db().await;
    let service = profile_service(
        &db,
        Arc::new(AllowResolver),
        facts(),
        Arc::default(),
        CategoryCheck::OneCall,
    )
    .with_retention(Arc::new(EveryTenant(std::time::Duration::MAX)));

    let view = service
        .read(&caller_in(Uuid::new_v4()), None, Uuid::new_v4())
        .await
        .unwrap();

    assert_eq!(
        view.categories.iter().map(|g| g.facts.len()).sum::<usize>(),
        facts().len()
    );
}

// --- One node, with what it owns and links to ---

fn learned(tool: &str, message: &str) -> crate::domain::profile_read::LearnedFrom {
    crate::domain::profile_read::LearnedFrom {
        tool: tool.to_owned(),
        message: Some(message.to_owned()),
        record: None,
    }
}

/// Priya, the project she works on, its commitment, a team that does the project, and the links.
struct Linked {
    facts: Vec<StoredFact>,
    links: Vec<crate::domain::profile_read::StoredLinkFact>,
}

impl Linked {
    fn new() -> Self {
        let mut priya = fact(Category::PERSON, "person", json!({ "name": "Priya Shah" }));
        priya.learned = vec![learned("chat", "m1")];
        let mut project = fact(
            Category::PROJECT,
            "project",
            json!({ "name": "Construct Browser onboarding" }),
        );
        project.learned = vec![
            learned("chat", "m1"),
            learned("chat", "m2"),
            learned("mail", "m3"),
        ];
        let mut promise = fact(
            Category::COMMITMENT,
            "commitment",
            json!({ "kind": "promise", "text": "send the interview script" }),
        );
        promise.owner = Some(project.node_key.clone());
        let team = fact(Category::TEAM, "team", json!({ "name": "Platform" }));
        let link = |kind: &str, from: &StoredFact, to: &StoredFact, fields, tool: &str| {
            crate::domain::profile_read::StoredLinkFact {
                link: crate::domain::profile::Link {
                    kind: kind.to_owned(),
                    from: from.node_key.clone(),
                    to: to.node_key.clone(),
                    fields,
                },
                learned: vec![learned(tool, "m")],
            }
        };
        let links = vec![
            link(
                "works_on",
                &priya,
                &project,
                json!({ "role": "lead" }),
                "chat",
            ),
            link("done_by", &project, &team, json!({}), "mail"),
            link("owner", &promise, &priya, json!({}), "chat"),
        ];
        Self {
            facts: vec![priya, project, promise, team],
            links,
        }
    }

    fn key(&self, kind: Category) -> NodeKey {
        self.facts
            .iter()
            .find(|fact| fact.category == kind)
            .unwrap()
            .node_key
            .clone()
    }

    async fn read(
        &self,
        resolver: Arc<dyn AuthZResolverApi>,
        node: &NodeKey,
    ) -> Result<crate::domain::profile_read::NodeDetails, DomainError> {
        let db = inmem_db().await;
        let service = profile_service_over(
            &db,
            resolver,
            Arc::new(FixedFacts::with_links(
                self.facts.clone(),
                self.links.clone(),
            )),
            Uuid::new_v4(),
            Arc::default(),
            CategoryCheck::OneCall,
        );
        let subject = Uuid::new_v4();
        service
            .read_node(&subject_in(Uuid::new_v4(), subject), None, subject, node)
            .await
    }
}

#[tokio::test]
async fn a_node_is_read_with_what_it_owns_what_it_links_to_and_where_it_was_learned() {
    let linked = Linked::new();

    let details = linked
        .read(Arc::new(AllowResolver), &linked.key(Category::PROJECT))
        .await
        .unwrap();

    assert_eq!(details.node.category, Category::PROJECT);
    let owned: Vec<&str> = details
        .owned
        .iter()
        .map(|fact| fact.property.as_str())
        .collect();
    assert_eq!(owned, ["commitment"]);
    let groups: Vec<(&str, usize)> = details
        .neighbours
        .iter()
        .map(|group| (group.link.as_str(), group.neighbours.len()))
        .collect();
    assert_eq!(
        groups,
        [("done_by", 1), ("works_on", 1)],
        "grouped by link kind"
    );
    let works_on = &details.neighbours[1].neighbours[0];
    assert_eq!(
        works_on.direction,
        crate::domain::profile_read::LinkDirection::In
    );
    assert_eq!(works_on.fields, json!({ "role": "lead" }));
    assert_eq!(works_on.node.category, Category::PERSON);
    assert_eq!(
        details.neighbours[0].neighbours[0].direction,
        crate::domain::profile_read::LinkDirection::Out
    );
    // The project's own three places and its two links: chat twice, mail once from the node, then the links.
    let tools: Vec<(&str, usize)> = details
        .learned_from
        .iter()
        .map(|count| (count.tool.as_str(), count.count))
        .collect();
    assert_eq!(tools, [("chat", 3), ("mail", 2)]);
}

#[tokio::test]
async fn a_reader_without_the_permission_for_projects_sees_no_project_and_no_neighbour_of_one() {
    let linked = Linked::new();
    let no_projects: Arc<dyn AuthZResolverApi> =
        Arc::new(CategoryResolver(&["person", "commitment", "team"]));

    let project = linked
        .read(Arc::clone(&no_projects), &linked.key(Category::PROJECT))
        .await;
    let priya = linked
        .read(no_projects, &linked.key(Category::PERSON))
        .await
        .unwrap();

    assert!(
        matches!(project, Err(DomainError::NoSuchFact(_))),
        "{project:?}"
    );
    let groups: Vec<&str> = priya
        .neighbours
        .iter()
        .map(|group| group.link.as_str())
        .collect();
    assert_eq!(
        groups,
        ["owner"],
        "works_on leads to a project, so it is not shown"
    );
    assert!(
        priya.learned_from.iter().all(|count| count.count <= 2),
        "a link to a project is not counted either"
    );
}

#[tokio::test]
async fn a_node_the_subject_does_not_have_is_not_found() {
    let linked = Linked::new();

    let missing = linked
        .read(
            Arc::new(AllowResolver),
            &NodeKey("construct:nothing".to_owned()),
        )
        .await;

    assert!(
        matches!(missing, Err(DomainError::NoSuchFact(_))),
        "{missing:?}"
    );
}

#[tokio::test]
async fn a_node_read_the_caller_may_not_make_is_audited_like_a_refused_profile_read() {
    let linked = Linked::new();
    let db = inmem_db().await;
    let events = Arc::new(RecordingProfileEvents::default());
    let service = profile_service_over(
        &db,
        Arc::new(CategoryResolver(&["person"])),
        Arc::new(FixedFacts::with_links(
            linked.facts.clone(),
            linked.links.clone(),
        )),
        Uuid::new_v4(),
        Arc::clone(&events),
        CategoryCheck::OneCall,
    );
    let subject = Uuid::new_v4();

    let refused = service
        .read_node(
            &subject_in(Uuid::new_v4(), subject),
            None,
            subject,
            &linked.key(Category::PROJECT),
        )
        .await;

    assert!(
        matches!(refused, Err(DomainError::NoSuchFact(_))),
        "{refused:?}"
    );
    let [event] = events.taken().try_into().expect("one event");
    assert!(event.categories.is_empty());
    assert_eq!(event.granted, [Category::PERSON]);
}

/// One node read of the linked fixture, the way a caller who may read every category makes it, with the audit
/// event it left.
async fn audited_node_read(
    personalization: bool,
    node: impl FnOnce(&Linked) -> NodeKey,
) -> (
    Result<(), DomainError>,
    crate::domain::profile_read::ProfileReadEvent,
) {
    let linked = Linked::new();
    let node = node(&linked);
    let db = inmem_db().await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    seed_subject_settings(
        &db,
        SubjectKey {
            tenant_id: tenant,
            subject_id: subject,
        },
        SubjectSettings {
            personalization_enabled: personalization,
            erasure_in_progress: false,
        },
    )
    .await;
    let events = Arc::new(RecordingProfileEvents::default());
    let service = profile_service_over(
        &db,
        Arc::new(AllowResolver),
        Arc::new(FixedFacts::with_links(linked.facts, linked.links)),
        Uuid::new_v4(),
        Arc::clone(&events),
        CategoryCheck::OneCall,
    );
    let read = service
        .read_node(&subject_in(tenant, subject), None, subject, &node)
        .await
        .map(|_| ());
    let [event] = events.taken().try_into().expect("one event");
    (read, event)
}

#[tokio::test]
async fn a_node_read_is_audited_with_the_categories_it_served() {
    let (read, event) = audited_node_read(true, |linked| linked.key(Category::PERSON)).await;

    assert!(read.is_ok(), "{read:?}");
    assert!(event.served);
    assert_eq!(
        event.granted,
        Category::all(crate::domain::profile::profile_schema())
    );
    // The person, and what it is linked to: the projects it works on, and their commitments. Not the unlinked team.
    assert_eq!(
        event.categories,
        [Category::COMMITMENT, Category::PERSON, Category::PROJECT]
    );
}

#[tokio::test]
async fn a_node_the_subject_does_not_hold_is_audited_as_served_and_refused() {
    let (read, event) = audited_node_read(true, |_| NodeKey("construct:nothing".to_owned())).await;

    assert!(matches!(read, Err(DomainError::NoSuchFact(_))), "{read:?}");
    assert!(event.served);
    assert_eq!(
        event.granted,
        Category::all(crate::domain::profile::profile_schema())
    );
    assert!(event.categories.is_empty());
}

#[tokio::test]
async fn a_node_read_with_personalization_off_is_audited_as_not_served() {
    let (read, event) = audited_node_read(false, |linked| linked.key(Category::PERSON)).await;

    assert!(matches!(read, Err(DomainError::NoSuchFact(_))), "{read:?}");
    assert!(!event.served);
    assert!(event.granted.is_empty(), "not asked when nothing is served");
    assert!(event.categories.is_empty());
}

#![allow(clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gts::GtsTypeId;
use serde_json::json;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry, Seed};
use types_registry_sdk::{
    BatchGetEntitiesRequest, BatchGetEntitiesResponse, EntityIdentity, EntityKey, EntityLookup,
    ListEntitiesRequest, ListEntitiesResponse, Ownership, TypesRegistryApi,
};

use super::TypesRegistryReader;
use crate::domain::error::{DomainError, RegistryRefusal};
use crate::domain::ports::type_registry::{
    RegisteredType, RegistryCaller, TypeEtag, TypeRead, TypeRegistry,
};
use crate::infra::canonical_mapping::QuotaResource;
use crate::test_support::{
    METRIC_OTHER, METRIC_REQUESTS, METRIC_TOKENS, ctx, metric_type_document, platform_registry,
};

const DEADLINE: Duration = Duration::from_millis(200);

async fn read_one(
    adapter: &TypesRegistryReader,
    id: &str,
    etag: Option<TypeEtag>,
) -> Result<TypeRead, DomainError> {
    let id = GtsTypeId::new(id);
    let mut answers = adapter
        .read_types(RegistryCaller::Platform, vec![(id.clone(), etag)])
        .await?;
    Ok(answers.remove(&id).expect("every asked id is answered"))
}

fn found(read: TypeRead) -> RegisteredType {
    match read {
        TypeRead::Found(registered) => *registered,
        other => panic!("expected a document, got {other:?}"),
    }
}

#[tokio::test]
async fn a_registered_type_reads_with_its_traits_schema_and_validator() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry, DEADLINE);
    let read = found(read_one(&adapter, METRIC_TOKENS, None).await.expect("read"));
    assert!(!read.is_abstract);
    assert_eq!(read.effective_traits["kind"], json!("counter"));
    let validator = read.payload.expect("concrete types compile");
    assert!(validator.is_valid(&json!({
        "type": METRIC_TOKENS,
        "metadata": { "region": "eu" }
    })));
    assert!(!validator.is_valid(&json!({
        "type": METRIC_TOKENS,
        "metadata": { "unknown": 1 }
    })));
}

#[tokio::test]
async fn an_unknown_or_deleted_type_reads_as_absent() {
    let registry = platform_registry();
    let deleted = "gts.cf.core.quota.metric.v1~cf.qetest.metric.gone.v1~";
    registry.seed_entity(
        Seed::new(
            deleted,
            metric_type_document(deleted, json!({ "kind": "counter" }), json!({})),
        )
        .deleted(),
    );
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    for id in [METRIC_OTHER, deleted] {
        assert!(
            matches!(
                read_one(&adapter, id, None).await.expect("read"),
                TypeRead::Absent
            ),
            "{id}"
        );
    }
}

#[tokio::test]
async fn an_abstract_type_has_no_validator() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry, DEADLINE);
    let base = found(
        read_one(&adapter, quota_resolver_sdk::QUOTA_METRIC_TYPE_ID, None)
            .await
            .expect("read"),
    );
    assert!(base.is_abstract);
    assert!(base.payload.is_err());
}

#[tokio::test]
async fn a_read_with_the_current_token_is_unchanged_until_the_type_changes() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    let etag = found(read_one(&adapter, METRIC_TOKENS, None).await.expect("read")).etag;

    assert!(matches!(
        read_one(&adapter, METRIC_TOKENS, Some(etag.clone()))
            .await
            .expect("read"),
        TypeRead::Unchanged
    ));
    registry.seed_entity(
        Seed::new(
            METRIC_TOKENS,
            metric_type_document(METRIC_TOKENS, json!({ "kind": "gauge" }), json!({})),
        )
        .version(2),
    );
    let revised = found(
        read_one(&adapter, METRIC_TOKENS, Some(etag))
            .await
            .expect("read"),
    );
    assert_eq!(revised.effective_traits["kind"], json!("gauge"));
}

/// The caller holds revision 1 and the adapter has since read revision 2:
/// the answer the adapter keeps is not the one the caller asks about.
#[tokio::test]
async fn a_read_with_a_token_older_than_the_last_answer_gets_the_document() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    let held = found(read_one(&adapter, METRIC_TOKENS, None).await.expect("read")).etag;
    registry.seed_entity(
        Seed::new(
            METRIC_TOKENS,
            metric_type_document(METRIC_TOKENS, json!({ "kind": "gauge" }), json!({})),
        )
        .version(2),
    );
    read_one(&adapter, METRIC_TOKENS, None).await.expect("read");

    let revised = found(
        read_one(&adapter, METRIC_TOKENS, Some(held))
            .await
            .expect("read"),
    );
    assert_eq!(revised.effective_traits["kind"], json!("gauge"));
}

#[tokio::test]
async fn several_types_are_read_with_one_batch_read() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    let answers = adapter
        .read_types(
            RegistryCaller::Platform,
            [METRIC_TOKENS, METRIC_REQUESTS, METRIC_OTHER]
                .into_iter()
                .map(|id| (GtsTypeId::new(id), None))
                .collect(),
        )
        .await
        .expect("read");
    assert_eq!(answers.len(), 3);
    assert_eq!(registry.platform_calls(Call::BatchGet), 1);
}

#[tokio::test]
async fn a_failed_read_is_unavailable() {
    let registry = platform_registry();
    registry.inject(
        Fault::on(Call::BatchGet).fail(
            CanonicalError::service_unavailable()
                .with_detail("down")
                .create(),
        ),
    );
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    let err = read_one(&adapter, METRIC_TOKENS, None)
        .await
        .expect_err("unavailable");
    assert!(
        matches!(err, DomainError::TypesRegistryUnavailable(_)),
        "{err:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_read_that_reaches_its_time_limit_is_unavailable() {
    let registry = platform_registry();
    registry.inject(Fault::on(Call::BatchGet).delay(Duration::from_secs(60)));
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    let err = read_one(&adapter, METRIC_TOKENS, None)
        .await
        .expect_err("timed out");
    assert!(
        matches!(err, DomainError::TypesRegistryUnavailable(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn every_read_asks_the_registry_itself() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    for _ in 0..2 {
        read_one(&adapter, METRIC_TOKENS, None).await.expect("read");
    }
    assert_eq!(registry.platform_calls(Call::BatchGet), 2);
}

#[tokio::test]
async fn a_request_reads_through_the_tenant_api_under_its_callers_context() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    let caller = ctx();
    let id = GtsTypeId::new(METRIC_TOKENS);
    let mut answers = adapter
        .read_types(RegistryCaller::Request(&caller), vec![(id.clone(), None)])
        .await
        .expect("read");
    found(answers.remove(&id).expect("answered"));
    assert_eq!(registry.platform_calls(Call::BatchGet), 0);
    let contexts = registry.caller_contexts(Call::BatchGet);
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].subject_id(), caller.subject_id());
    assert_eq!(contexts[0].subject_tenant_id(), caller.subject_tenant_id());
}

#[tokio::test]
async fn the_platform_reads_through_the_platform_api() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    found(read_one(&adapter, METRIC_TOKENS, None).await.expect("read"));
    assert_eq!(registry.platform_calls(Call::BatchGet), 1);
    assert!(registry.caller_contexts(Call::BatchGet).is_empty());
}

/// A refusal of a request's caller is that caller's, kept as the registry gave
/// it, not an outage; the same answer to the platform stays an outage.
#[tokio::test]
async fn a_refusal_of_a_requests_caller_is_a_denial_not_an_outage() {
    let registry = platform_registry();
    let adapter = TypesRegistryReader::new(registry.clone(), registry.clone(), DEADLINE);
    let caller = ctx();
    let id = GtsTypeId::new(METRIC_TOKENS);
    for refusal in [
        QuotaResource::permission_denied()
            .with_reason("FORBIDDEN")
            .create(),
        CanonicalError::unauthenticated()
            .with_reason("TOKEN_EXPIRED")
            .create(),
    ] {
        registry.inject(Fault::on(Call::BatchGet).first(1).fail(refusal.clone()));
        let err = adapter
            .read_types(RegistryCaller::Request(&caller), vec![(id.clone(), None)])
            .await
            .expect_err("refused");
        assert_eq!(
            err,
            DomainError::RegistryRefusedCaller(RegistryRefusal(Box::new(refusal.clone())))
        );
        let answered = CanonicalError::from(err);
        assert_eq!(answered.status_code(), refusal.status_code());
        assert_eq!(answered.to_string(), refusal.to_string());

        registry.inject(Fault::on(Call::BatchGet).first(1).fail(refusal));
        let err = read_one(&adapter, METRIC_TOKENS, None)
            .await
            .expect_err("refused");
        assert!(
            matches!(err, DomainError::TypesRegistryUnavailable(_)),
            "{err:?}"
        );
    }
}

/// The tenant API answers a type the caller's tenant owns; the catalogue is
/// shared by every caller, so only global types are answered.
#[tokio::test]
async fn a_type_that_is_not_global_is_absent() {
    let registry = platform_registry();
    let tenant: Arc<dyn TypesRegistryApi> = Arc::new(TenantOwned(registry.clone()));
    let adapter = TypesRegistryReader::new(registry.clone(), tenant, DEADLINE);
    let caller = ctx();
    let id = GtsTypeId::new(METRIC_TOKENS);
    let mut answers = adapter
        .read_types(RegistryCaller::Request(&caller), vec![(id.clone(), None)])
        .await
        .expect("read");
    assert!(
        matches!(answers.remove(&id), Some(TypeRead::Absent)),
        "a tenant-owned type is not served"
    );
}

/// The mock's tenant reads, with every entity reported as owned by the
/// caller's tenant.
struct TenantOwned(Arc<MockTypesRegistry>);

#[async_trait::async_trait]
impl TypesRegistryApi for TenantOwned {
    async fn batch_get_entities(
        &self,
        ctx: &SecurityContext,
        request: BatchGetEntitiesRequest,
    ) -> Result<BatchGetEntitiesResponse, CanonicalError> {
        let mut answers =
            TypesRegistryApi::batch_get_entities(self.0.as_ref(), ctx, request).await?;
        for lookup in answers.0.values_mut() {
            if let EntityLookup::Found { entity, .. } = lookup {
                entity.ownership = Ownership::ContextTenant;
            }
        }
        Ok(answers)
    }

    async fn list_entities(
        &self,
        ctx: &SecurityContext,
        request: ListEntitiesRequest,
    ) -> Result<ListEntitiesResponse, CanonicalError> {
        TypesRegistryApi::list_entities(self.0.as_ref(), ctx, request).await
    }

    async fn batch_resolve_identities(
        &self,
        ctx: &SecurityContext,
        keys: Vec<EntityKey>,
    ) -> Result<HashMap<EntityKey, Option<EntityIdentity>>, CanonicalError> {
        TypesRegistryApi::batch_resolve_identities(self.0.as_ref(), ctx, keys).await
    }
}

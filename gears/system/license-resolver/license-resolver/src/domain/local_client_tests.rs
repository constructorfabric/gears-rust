//! Unit tests for the boundary the local client draws: domain errors become
//! canonical errors, decisions pass through.

use license_resolver_sdk::{
    LicenseResolverPluginClient, PrincipalSubject, Resource, Subject, SubjectInput, field,
};
use serde_json::json;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::Problem;

use super::*;
use crate::domain::ports::{LicenseMetrics, NoopMetrics};
use crate::domain::principal::PrincipalMapper;
use crate::domain::test_support::{
    FakeContractRegistry, MODEL_USAGE_RESOURCE, MockPlugin, SEAT_SUBJECT, USER_SUBJECT,
    conforming_request, empty_hub, hub_with_registry_and_plugin, model_usage, principal_mapping,
    resource, subject, test_instance_id, test_tenant,
};
use crate::domain::validation::ContractValidator;
use uuid::Uuid;

const VENDOR: &str = "constructorfabric";

fn client(hub: Arc<ClientHub>, registry: FakeContractRegistry) -> LicenseResolverLocalClient {
    let registry: Arc<dyn crate::domain::ContractRegistry> = Arc::new(registry);
    let svc = Arc::new(Service::new(
        hub,
        VENDOR.to_owned(),
        ContractValidator::new(registry.clone()),
        PrincipalMapper::new(principal_mapping(&[("user", SEAT_SUBJECT)]), registry),
        Arc::new(NoopMetrics) as Arc<dyn LicenseMetrics>,
    ));
    LicenseResolverLocalClient::new(svc)
}

fn platform(client: &LicenseResolverLocalClient) -> &dyn PlatformLicenseResolverApi {
    client
}

fn tenant(client: &LicenseResolverLocalClient) -> &dyn LicenseResolverApi {
    client
}

fn public(request: LicenseCheckRequest) -> PlatformIsLicensedRequest {
    PlatformIsLicensedRequest::new(request.tenant_id, request.subject, request.resource)
}

fn check(subject: impl Into<SubjectInput>, resource: Resource) -> PlatformIsLicensedRequest {
    PlatformIsLicensedRequest::new(test_tenant(), subject, resource)
}

fn caller(subject_type: Option<&str>) -> SecurityContext {
    let builder = SecurityContext::builder()
        .subject_id(Uuid::from_u128(7))
        .subject_tenant_id(Uuid::from_u128(42));
    match subject_type {
        Some(subject_type) => builder.subject_type(subject_type),
        None => builder,
    }
    .build()
    .expect("valid security context")
}

fn seat_of(id: Uuid) -> Subject {
    subject(SEAT_SUBJECT, Some(&id.to_string()), json!({}))
}

fn granting_plugin() -> Arc<dyn LicenseResolverPluginClient> {
    MockPlugin::granting() as Arc<dyn LicenseResolverPluginClient>
}

#[tokio::test]
async fn a_decision_passes_through_the_boundary() {
    let client = client(
        hub_with_registry_and_plugin(&test_instance_id(), VENDOR, granting_plugin()),
        FakeContractRegistry::with_test_contracts(),
    );
    let decision = platform(&client)
        .is_licensed(
            PlatformSecurityContext::outbound_marker(),
            public(conforming_request()),
        )
        .await
        .expect("conforming check succeeds");
    assert!(decision.granted);
}

#[tokio::test]
async fn a_contract_violation_becomes_invalid_request() {
    let client = client(
        hub_with_registry_and_plugin(&test_instance_id(), VENDOR, granting_plugin()),
        FakeContractRegistry::with_test_contracts(),
    );
    let req = check(
        subject(USER_SUBJECT, None, json!({ "category": 42 })),
        resource(
            MODEL_USAGE_RESOURCE,
            None,
            json!({ "model_vendor": "openai", "model_name": "gpt-4o" }),
        ),
    );
    let err = platform(&client)
        .is_licensed(PlatformSecurityContext::outbound_marker(), req)
        .await
        .expect_err("a non-conforming request must be refused");
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "got: {err:?}"
    );
    let wire = serde_json::to_value(Problem::from_error(&err).expect("problem renders")).unwrap();
    assert_eq!(
        wire.pointer("/context/field_violations/0/reason")
            .and_then(|v| v.as_str()),
        Some(field::SCHEMA_MISMATCH)
    );
    assert!(wire.pointer("/context/field_violations/1").is_none());
}

/// Hub without a types-registry → `TypesRegistryUnavailable` → the caller sees a
/// retryable unavailable, never a grant.
#[tokio::test]
async fn an_unreachable_registry_becomes_service_unavailable() {
    let client = client(empty_hub(), FakeContractRegistry::with_test_contracts());
    let err = platform(&client)
        .is_licensed(
            PlatformSecurityContext::outbound_marker(),
            public(conforming_request()),
        )
        .await
        .expect_err("no registry means no answer");
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "expected ServiceUnavailable, got: {err:?}"
    );
}

#[tokio::test]
async fn a_principal_subject_is_checked_as_its_mapped_subject() {
    let plugin = MockPlugin::granting();
    let client = client(
        hub_with_registry_and_plugin(
            &test_instance_id(),
            VENDOR,
            plugin.clone() as Arc<dyn LicenseResolverPluginClient>,
        ),
        FakeContractRegistry::with_test_contracts(),
    );
    let id = Uuid::from_u128(7);

    let decision = platform(&client)
        .is_licensed(
            PlatformSecurityContext::outbound_marker(),
            check(PrincipalSubject::new("user", id), model_usage()),
        )
        .await
        .expect("mapped principal check succeeds");

    assert!(decision.granted);
    assert_eq!(plugin.seen()[0].subject, seat_of(id));
}

#[tokio::test]
async fn the_tenant_plane_takes_subject_and_tenant_from_the_context() {
    let plugin = MockPlugin::granting();
    let client = client(
        hub_with_registry_and_plugin(
            &test_instance_id(),
            VENDOR,
            plugin.clone() as Arc<dyn LicenseResolverPluginClient>,
        ),
        FakeContractRegistry::with_test_contracts(),
    );

    let decision = tenant(&client)
        .is_licensed(caller(Some("user")), IsLicensedRequest::new(model_usage()))
        .await
        .expect("tenant-plane check succeeds");

    assert!(decision.granted);
    let seen = plugin.seen();
    assert_eq!(seen[0].subject, seat_of(Uuid::from_u128(7)));
    assert_eq!(seen[0].tenant_id, Uuid::from_u128(42));
}

#[tokio::test]
async fn a_caller_without_a_principal_type_is_not_granted() {
    let plugin = MockPlugin::granting();
    let client = client(
        hub_with_registry_and_plugin(
            &test_instance_id(),
            VENDOR,
            plugin.clone() as Arc<dyn LicenseResolverPluginClient>,
        ),
        FakeContractRegistry::with_test_contracts(),
    );

    let decision = tenant(&client)
        .is_licensed(caller(None), IsLicensedRequest::new(model_usage()))
        .await
        .expect("an unmapped caller is a decision");

    assert!(!decision.granted);
    assert!(plugin.seen().is_empty());
}

/// A tenant-plane check reads types-registry as its caller; selecting the plugin
/// is the platform's, and so is every read of a platform-plane check.
#[tokio::test]
async fn the_tenant_plane_reads_the_registry_as_its_caller_and_selects_as_the_platform() {
    use types_registry_sdk::testing_platform::Call;

    let (hub, discovery) =
        crate::domain::test_support::counting_hub_with_registry_only(&test_instance_id(), VENDOR);
    hub.register_scoped::<dyn LicenseResolverPluginClient>(
        toolkit::client_hub::ClientScope::gts_id(&test_instance_id()),
        granting_plugin(),
    );
    let registry = FakeContractRegistry::with_test_contracts();
    let callers = registry.callers();
    let client = client(hub, registry);

    tenant(&client)
        .is_licensed(caller(Some("user")), IsLicensedRequest::new(model_usage()))
        .await
        .expect("tenant-plane check succeeds");

    let seen = callers.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|c| *c == Some(Uuid::from_u128(7))),
        "every contract read is the caller's: {seen:?}"
    );
    assert_eq!(
        discovery.platform_calls(Call::List),
        1,
        "selection is the platform's"
    );
    assert!(discovery.caller_contexts(Call::List).is_empty());

    callers.lock().unwrap().clear();
    platform(&client)
        .is_licensed(
            PlatformSecurityContext::outbound_marker(),
            public(conforming_request()),
        )
        .await
        .expect("platform-plane check succeeds");
    let seen = callers.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(Option::is_none), "{seen:?}");
}

/// The registry's refusal of a tenant-plane caller reaches that caller as the
/// registry answered it, 401 or 403, as other gears return it; no backend is
/// asked.
#[tokio::test]
async fn a_registry_refusal_of_the_tenant_caller_is_returned_unchanged() {
    for refusal in [
        RegistryResource::permission_denied()
            .with_reason("FORBIDDEN")
            .create(),
        CanonicalError::unauthenticated()
            .with_reason("TOKEN_EXPIRED")
            .create(),
    ] {
        let plugin = MockPlugin::granting();
        let client = client(
            hub_with_registry_and_plugin(
                &test_instance_id(),
                VENDOR,
                plugin.clone() as Arc<dyn LicenseResolverPluginClient>,
            ),
            FakeContractRegistry::with_test_contracts().refusing_requests(refusal.clone()),
        );

        let err = tenant(&client)
            .is_licensed(caller(Some("user")), IsLicensedRequest::new(model_usage()))
            .await
            .expect_err("refused");

        assert_eq!(
            Problem::from(err).status,
            Problem::from(refusal).status,
            "the registry's status reaches the caller"
        );
        assert!(plugin.seen().is_empty());
    }
}

#[toolkit_canonical_errors::resource_error(gts_id!("cf.core.types_registry.entity.v1~"))]
struct RegistryResource;

use super::*;
use serde_json::json;

#[test]
fn type_key_drops_minor_versions() {
    assert_eq!(
        type_key("gts.cf.core.lic.subj.v1.2~acme.app.iam.user.v3.10~"),
        "gts.cf.core.lic.subj.v1~acme.app.iam.user.v3~"
    );
    assert_eq!(
        type_key("gts.cf.core.lic.subj.v1~acme.app.iam.user.v1~"),
        "gts.cf.core.lic.subj.v1~acme.app.iam.user.v1~"
    );
    assert_eq!(type_key("not a gts id"), "not a gts id");
}

#[test]
fn covers_follows_derivation() {
    let user = GtsTypeId::new("gts.cf.core.lic.subj.v1~acme.app.iam.user.v1~");
    let admin =
        GtsTypeId::new("gts.cf.core.lic.subj.v1~acme.app.iam.user.v1.1~acme.app.iam.admin.v1~");
    let service = GtsTypeId::new("gts.cf.core.lic.subj.v1~acme.app.iam.service.v1~");
    assert!(covers(&user, &user));
    assert!(covers(&user, &admin));
    assert!(!covers(&admin, &user));
    assert!(!covers(&user, &service));
    let (bad_base, bad_subject) = (GtsTypeId::new("acme.us"), GtsTypeId::new("acme.user"));
    assert!(!covers(&bad_base, &bad_subject));
}

#[tokio::test]
async fn ensure_registered_fails_on_a_missing_type() {
    use types_registry_sdk::testing_platform::MockTypesRegistry;

    let hub = Arc::new(ClientHub::new());
    Arc::new(MockTypesRegistry::new()).install(&hub);
    let resolver = TypeResolver::new(hub);
    let missing = GtsTypeId::new("gts.cf.core.lic.subj.v1~test.le.app.user.v1~");
    assert!(matches!(
        resolver.ensure_registered(&[missing]).await,
        Err(DomainError::Internal(_))
    ));
    assert!(resolver.ensure_registered(&[]).await.is_ok());
}

#[tokio::test]
async fn conditions_address_the_subject_and_resource_contracts() {
    let env = crate::test_support::env().await;
    let resolver = TypeResolver::new(Arc::clone(&env.hub));
    let terms = crate::test_support::terms();
    let (mut violations, mut seen) = (Vec::new(), Schemas::new());
    resolver
        .validate_terms(
            &crate::test_support::ctx(uuid::Uuid::new_v4()),
            "g",
            &terms,
            &mut violations,
            &mut seen,
        )
        .await
        .unwrap();
    assert!(violations.is_empty(), "{violations:?}");
    let schema = conditions_schema(&terms, &seen).unwrap();
    for (part, t) in [
        ("subject", &terms.subject_type),
        ("resource", &terms.resource.gts_type),
    ] {
        let expected = seen[t.as_ref()]
            .as_ref()
            .unwrap()
            .resolved_schema
            .clone()
            .unwrap();
        assert_eq!(schema["properties"][part], expected, "{part}");
    }

    let mut unknown = terms.clone();
    unknown.subject_type = GtsTypeId::new("gts.cf.core.lic.subj.v1~test.le.app.nope.v1~");
    assert!(conditions_schema(&unknown, &seen).is_none());
}

/// A registered contract whose `admitted_subjects` is not a list of strings is
/// unusable, as license-resolver reports it: not the caller's fault. The
/// registry refuses such traits at admission, so the read is altered here.
#[tokio::test]
async fn an_unusable_admitted_subjects_trait_is_internal() {
    use crate::test_support::{RESOURCE, USER};

    let hub = Arc::new(ClientHub::new());
    crate::test_support::registry().install(&hub);
    let Lookup::Found(mut resource) = TypeResolver::new(hub)
        .lookup(Caller::Platform, RESOURCE)
        .await
        .unwrap()
    else {
        panic!("{RESOURCE} is registered");
    };
    let user = GtsTypeId::new(USER);
    assert!(admits(&resource, &user).unwrap());
    for traits in [
        json!({ "admitted_subjects": USER }),
        json!({ "admitted_subjects": [7] }),
    ] {
        resource.effective_traits = Some(traits);
        assert!(matches!(
            admits(&resource, &user),
            Err(DomainError::Internal(_))
        ));
    }
}

#[tokio::test]
async fn writes_read_as_the_caller_and_check_explain_and_the_start_check_as_the_platform() {
    use types_registry_sdk::testing_platform::Call;

    let registry = crate::test_support::registry();
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    let resolver = TypeResolver::new(hub);
    let caller = crate::test_support::ctx(uuid::Uuid::new_v4());
    let terms = crate::test_support::terms();
    let (mut violations, mut seen) = (Vec::new(), Schemas::new());
    resolver
        .validate_terms(&caller, "g", &terms, &mut violations, &mut seen)
        .await
        .unwrap();
    assert!(violations.is_empty(), "{violations:?}");
    let contexts = registry.caller_contexts(Call::BatchGet);
    assert!(!contexts.is_empty());
    assert!(
        contexts
            .iter()
            .all(|c| c.subject_id() == caller.subject_id()
                && c.subject_tenant_id() == caller.subject_tenant_id())
    );
    assert_eq!(registry.platform_calls(Call::BatchGet), 0);

    resolver
        .ensure_registered(std::slice::from_ref(&terms.subject_type))
        .await
        .unwrap();
    assert_eq!(registry.platform_calls(Call::BatchGet), 1);

    // Check-explain is a usage path: its contracts are read as the platform.
    let callers = registry.caller_contexts(Call::BatchGet).len();
    let subject = Subject {
        gts_type: terms.subject_type.clone(),
        id: Some("u-1".to_owned()),
        metadata: serde_json::Map::new(),
    };
    let resource = Resource {
        gts_type: GtsTypeId::new(crate::test_support::RESOURCE),
        id: None,
        metadata: serde_json::Map::new(),
    };
    let mut violations = Vec::new();
    resolver
        .validate_check(&subject, &resource, &mut violations)
        .await
        .unwrap();
    assert!(violations.is_empty(), "{violations:?}");
    assert!(registry.platform_calls(Call::BatchGet) > 1);
    assert_eq!(registry.caller_contexts(Call::BatchGet).len(), callers);
}

#[tokio::test]
async fn a_refused_request_is_the_callers_refusal_not_an_outage() {
    use types_registry_sdk::testing_platform::{Call, Fault};

    let registry = crate::test_support::registry();
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    let resolver = TypeResolver::new(hub);
    let caller = crate::test_support::ctx(uuid::Uuid::new_v4());
    let terms = crate::test_support::terms();
    let denied = || {
        RegistryResource::permission_denied()
            .with_reason("FORBIDDEN")
            .create()
    };
    let unauthenticated = CanonicalError::unauthenticated()
        .with_reason("TOKEN_EXPIRED")
        .create();
    for (refusal, is_expected) in [
        (
            denied(),
            (|e: &DomainError| matches!(e, DomainError::PermissionDenied))
                as fn(&DomainError) -> bool,
        ),
        (unauthenticated, |e| {
            matches!(e, DomainError::Unauthenticated)
        }),
    ] {
        registry.inject(Fault::on(Call::BatchGet).first(1).fail(refusal));
        let (mut violations, mut seen) = (Vec::new(), Schemas::new());
        let err = resolver
            .validate_terms(&caller, "g", &terms, &mut violations, &mut seen)
            .await
            .expect_err("refused");
        assert!(is_expected(&err), "{err:?}");
    }

    registry.inject(Fault::on(Call::BatchGet).first(1).fail(denied()));
    let err = resolver
        .ensure_registered(std::slice::from_ref(&terms.subject_type))
        .await
        .expect_err("refused");
    assert!(
        matches!(err, DomainError::DependencyUnavailable(_)),
        "{err:?}"
    );
}

/// A refused credential answers 401 with the listener's token.
#[test]
fn an_unauthenticated_caller_is_a_401() {
    use toolkit_canonical_errors::Problem;

    let problem = serde_json::to_value(Problem::from(CanonicalError::from(
        DomainError::Unauthenticated,
    )))
    .expect("json");
    assert_eq!(problem["status"], 401, "{problem}");
    assert_eq!(problem["context"]["reason"], "AUTHN_FAILED", "{problem}");
}

/// The registry's own resource, for a refusal the fake registry answers.
#[toolkit_canonical_errors::resource_error(gts_id!("cf.core.types_registry.entity.v1~"))]
struct RegistryResource;

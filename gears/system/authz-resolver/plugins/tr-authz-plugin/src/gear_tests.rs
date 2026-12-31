use std::sync::Arc;

use authz_resolver_sdk::models::{
    Action, EvaluationRequest, EvaluationRequestContext, Resource, Subject, TenantContext,
};
use authz_resolver_sdk::{
    AuthZResolverError, AuthZResolverPluginClient, AuthZResolverPluginSpecV1,
    EvaluationBatchRequest, EvaluationsSemantic, TenantMode,
};
use serde_json::json;
use tenant_resolver_sdk::PlatformTenantResolverApi;
use tenant_resolver_sdk::testing::MockTenantResolver;
use tokio_util::sync::CancellationToken;
use toolkit::Gear;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::config::ConfigProvider;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability as _};
use uuid::Uuid;

use super::TrAuthZPlugin;
use crate::domain::test_support::tenant;

const SEGMENT: &str = "cf.builtin.tr_authz_resolver.plugin.v1";

struct Config(serde_json::Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

fn ctx(hub: &Arc<ClientHub>, priority: i16, cancel: CancellationToken) -> GearCtx {
    hub.for_gear(TrAuthZPlugin::MODULE_NAME)
        .install_binding::<dyn tenant_resolver_sdk::PlatformTenantResolverApi>("tenant-resolver")
        .expect("tenant resolver binding");
    GearCtx::new(
        TrAuthZPlugin::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(Config(json!({
            TrAuthZPlugin::MODULE_NAME: { "config": {
                "vendor": "acme",
                "priority": priority,
            } }
        }))),
        Arc::clone(hub),
        cancel,
    )
}

fn instance(priority: i16) -> (String, serde_json::Value) {
    let (id, content) =
        PluginV1::<AuthZResolverPluginSpecV1>::build_registration(SEGMENT, "acme", priority)
            .expect("plugin instance serializes");
    (id.as_ref().to_owned(), content)
}

fn host() -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    hub.for_gear("tenant-resolver")
        .register::<dyn PlatformTenantResolverApi>(Arc::new(MockTenantResolver::with_tenants(
            Vec::new(),
        )));
    hub
}

fn backend_published(hub: &ClientHub, id: &str) -> bool {
    hub.try_get_scoped::<dyn AuthZResolverPluginClient>(&ClientScope::gts_id(id))
        .is_some()
}

/// The manifest the runtime publishes for `priority`, without `init`.
fn manifest(priority: i16) -> GtsManifest {
    TrAuthZPlugin::default()
        .descriptor()
        .build_gts_manifest(&Config(json!({
            TrAuthZPlugin::MODULE_NAME: { "config": { "vendor": "acme", "priority": priority } }
        })))
        .expect("manifest")
}

/// `init` with the admitted manifest for `priority`, as the runtime calls it.
async fn admitted_init(hub: &Arc<ClientHub>, priority: i16) -> anyhow::Result<()> {
    TrAuthZPlugin::default()
        .init(
            &ctx(hub, priority, CancellationToken::new())
                .with_gts_publication_manifest_for_test(Arc::new(manifest(priority))),
        )
        .await
}

#[test]
fn the_manifest_is_the_configured_instance() {
    assert_eq!(
        manifest(7).documents(),
        [instance(7)]
            .map(|(id, document)| (types_registry_sdk::GtsId::try_new(&id).unwrap(), document))
    );
}

#[tokio::test]
async fn init_binds_the_admitted_instance() {
    let hub = host();

    admitted_init(&hub, 7)
        .await
        .expect("init with an admitted manifest");

    assert!(backend_published(&hub, &instance(7).0));
}

/// A request of `subject`: a list (`resource` `None`) or a read of a resource
/// owned by `resource`'s tenant, in `mode` without an explicit root.
fn request(subject: Uuid, resource: Option<Uuid>, mode: TenantMode) -> EvaluationRequest {
    EvaluationRequest {
        subject: Subject {
            id: Uuid::now_v7(),
            subject_type: None,
            properties: [("tenant_id".to_owned(), json!(subject.to_string()))]
                .into_iter()
                .collect(),
        },
        action: Action {
            name: if resource.is_some() { "get" } else { "list" }.to_owned(),
        },
        resource: Resource {
            resource_type: "test".to_owned(),
            id: resource.map(|_| Uuid::now_v7()),
            properties: resource
                .map(|owner| ("owner_tenant_id".to_owned(), json!(owner.to_string())))
                .into_iter()
                .collect(),
        },
        context: EvaluationRequestContext {
            tenant_context: Some(TenantContext {
                mode,
                ..TenantContext::default()
            }),
            token_scopes: vec![],
            require_constraints: true,
            capabilities: vec![],
            supported_properties: vec![],
            bearer_token: None,
        },
    }
}

/// Requests of `subject` covering a rule that drains descendants (R8) and
/// rules that allow without asking the resolver anything: R7 (root only, no
/// explicit root) and R4 and R3 over the subject's own tenant.
fn requests(subject: Uuid) -> Vec<(&'static str, EvaluationRequest)> {
    vec![
        ("R8", request(subject, None, TenantMode::Subtree)),
        ("R7", request(subject, None, TenantMode::RootOnly)),
        (
            "R4 same tenant",
            request(subject, Some(subject), TenantMode::Subtree),
        ),
        (
            "R3 same tenant",
            request(subject, Some(subject), TenantMode::RootOnly),
        ),
    ]
}

/// Registration may follow startup. Until then, even local rules must fail with
/// `ServiceUnavailable`.
#[tokio::test]
async fn starts_without_a_tenant_resolver_and_uses_one_registered_later() {
    let hub = Arc::new(ClientHub::new());
    let (id, _) = instance(7);

    admitted_init(&hub, 7)
        .await
        .expect("init needs no tenant resolver");
    let client = hub
        .try_get_scoped::<dyn AuthZResolverPluginClient>(&ClientScope::gts_id(&id))
        .expect("the admitted instance is bound");

    let subject = Uuid::now_v7();
    let batch = || {
        EvaluationBatchRequest::from_requests(
            requests(subject).into_iter().map(|(_, r)| r).collect(),
            EvaluationsSemantic::ExecuteAll,
        )
    };
    for (rule, request) in requests(subject) {
        let err = client
            .evaluate(request)
            .await
            .expect_err("no resolver: the evaluation fails, it is not denied or allowed");
        assert!(
            matches!(err, AuthZResolverError::ServiceUnavailable(_)),
            "{rule}: {err:?}"
        );
    }
    let err = client
        .evaluate_batch(&batch())
        .await
        .expect_err("no resolver: the batch fails");
    assert!(
        matches!(err, AuthZResolverError::ServiceUnavailable(_)),
        "{err:?}"
    );

    hub.for_gear("tenant-resolver")
        .register::<dyn PlatformTenantResolverApi>(Arc::new(MockTenantResolver::with_tenants(
            vec![tenant(subject, None)],
        )));
    for (rule, request) in requests(subject) {
        let response = client
            .evaluate(request)
            .await
            .expect("the resolver registered later answers");
        assert!(response.decision, "{rule}: allowed");
    }
    let responses = client
        .evaluate_batch(&batch())
        .await
        .expect("the batch is answered");
    assert!(responses.iter().all(|r| r.decision), "{responses:?}");
}

/// Outside the runtime there is no admitted manifest: nothing is bound.
#[tokio::test]
async fn init_without_an_admitted_manifest_binds_nothing() {
    let hub = host();
    let (id, _) = instance(7);

    let error = TrAuthZPlugin::default()
        .init(&ctx(&hub, 7, CancellationToken::new()))
        .await
        .expect_err("no admitted manifest");

    assert!(
        format!("{error:#}").contains("admitted GTS manifest"),
        "{error:#}"
    );
    assert!(!backend_published(&hub, &id));
}

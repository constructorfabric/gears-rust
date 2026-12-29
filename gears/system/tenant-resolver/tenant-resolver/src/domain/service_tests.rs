use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tenant_resolver_sdk::testing::TenantTree;
use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions,
    GetDescendantsPage, GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions,
    GetTenantResponse, GetTenantsRequest, GetTenantsResponse, IsAncestorOptions,
    IsAncestorResponse, MAX_GET_TENANTS_IDS, TenantId, TenantInfo, TenantResolverPluginBackend,
    TenantResolverPluginSpecV1, TenantStatus, is_tenant_not_found, tenant_not_found,
};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::gts::PluginV1;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformIdentity, PlatformSecurityContext};
use tracing_test::traced_test;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::{DISCOVERY_BUDGET, Service};
use crate::domain::DomainError;

/// An error scope for the failures the fake registry answers with.
#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.core.types_registry.entity.v1~"))]
struct Catalogue;

const ROOT: TenantId = TenantId(Uuid::from_u128(1));
const CHILD: TenantId = TenantId(Uuid::from_u128(2));

/// A plugin backend over a two-tenant tree that answers every call with
/// `failure` once one is set, and counts the calls it receives. With
/// `answers_for` it answers every lookup about that tenant, whatever was asked.
#[derive(Default)]
struct Backend {
    tree: Option<TenantTree>,
    failure: Mutex<Option<CanonicalError>>,
    answers_for: Option<TenantId>,
    calls: Mutex<usize>,
}

impl Backend {
    fn tree() -> Self {
        Self {
            tree: Some(TenantTree::new([
                TenantInfo::new(ROOT, "root", TenantStatus::Active),
                TenantInfo::new(CHILD, "child", TenantStatus::Active).with_parent_id(ROOT),
            ])),
            ..Self::default()
        }
    }

    fn failing(error: CanonicalError) -> Self {
        let backend = Self::tree();
        *backend.failure.lock().unwrap() = Some(error);
        backend
    }

    fn answering_for(id: TenantId) -> Self {
        Self {
            answers_for: Some(id),
            ..Self::tree()
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }

    fn serve(&self) -> Result<&TenantTree, CanonicalError> {
        *self.calls.lock().unwrap() += 1;
        if let Some(error) = self.failure.lock().unwrap().clone() {
            return Err(error);
        }
        self.tree
            .as_ref()
            .ok_or_else(|| CanonicalError::internal("no tree").create())
    }
}

#[async_trait]
impl TenantResolverPluginBackend for Backend {
    async fn get_tenant(
        &self,
        _: PlatformSecurityContext,
        id: TenantId,
        _: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        self.serve()?.get_tenant(self.answers_for.unwrap_or(id))
    }
    async fn get_root_tenant(
        &self,
        _: PlatformSecurityContext,
        _: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        self.serve()?.get_root_tenant()
    }
    async fn get_tenants(
        &self,
        _: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        let req = self
            .answers_for
            .map_or(req, |id| GetTenantsRequest::new(vec![id]));
        self.serve()?.get_tenants(&req)
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        self.serve()?
            .get_ancestors(self.answers_for.unwrap_or(id), &options)
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.serve()?
            .get_descendants(self.answers_for.unwrap_or(id), &options)
    }
    async fn is_ancestor(
        &self,
        _: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        self.serve()?
            .is_ancestor(ancestor_id, descendant_id, &options)
    }
}

fn local() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

struct Host {
    hub: Arc<ClientHub>,
    registry: Arc<MockTypesRegistry>,
}

impl Host {
    fn new() -> Self {
        let hub = Arc::new(ClientHub::new());
        let registry = Arc::new(MockTypesRegistry::new());
        registry.install(&hub);
        Self { hub, registry }
    }

    /// A stored instance whose plugin did not start in this process.
    fn stored_plugin(&self, segment: &str, vendor: &str, priority: i16) -> String {
        let (id, content) =
            PluginV1::<TenantResolverPluginSpecV1>::build_registration(segment, vendor, priority)
                .expect("plugin instance serializes");
        self.registry.seed(id.as_ref(), content);
        id.as_ref().to_owned()
    }

    /// A stored instance whose plugin registered its scoped backend.
    fn running_plugin(&self, segment: &str, vendor: &str, priority: i16) -> String {
        self.running(segment, vendor, priority, Arc::new(Backend::tree()))
    }

    /// A stored instance whose plugin is served by `backend`.
    fn running(
        &self,
        segment: &str,
        vendor: &str,
        priority: i16,
        backend: Arc<dyn TenantResolverPluginBackend>,
    ) -> String {
        let id = self.stored_plugin(segment, vendor, priority);
        self.hub
            .register_scoped::<dyn TenantResolverPluginBackend>(ClientScope::gts_id(&id), backend);
        id
    }

    fn service(&self) -> Service {
        Service::new(Arc::clone(&self.hub), "acme".to_owned())
    }
}

#[tokio::test]
async fn selects_the_vendor_winner_from_a_later_discovery_page() {
    let host = Host::new();
    // More than one default page (50) of other vendors' instances, sorted before the winner.
    for n in 0..60 {
        host.running_plugin(&format!("cf.test.a{n:02}.plugin.v1"), "other", 1);
    }
    let winner = host.running_plugin("cf.test.zz.plugin.v1", "acme", 10);

    let selected = host
        .service()
        .resolve_plugin()
        .await
        .expect("plugin resolves");

    assert_eq!(selected, winner);
    assert!(
        host.registry.calls(Call::List) >= 2,
        "discovery followed the cursor"
    );
}

#[tokio::test]
async fn keeps_priority_selection_among_the_vendor_instances() {
    let host = Host::new();
    host.running_plugin("cf.test.low.plugin.v1", "acme", 50);
    let preferred = host.running_plugin("cf.test.high.plugin.v1", "acme", 10);
    host.running_plugin("cf.test.foreign.plugin.v1", "other", 0);

    let selected = host
        .service()
        .resolve_plugin()
        .await
        .expect("plugin resolves");

    assert_eq!(selected, preferred);
}

#[tokio::test]
async fn skips_a_stored_instance_whose_plugin_is_not_running_in_this_process() {
    let host = Host::new();
    // Published by an earlier boot with a winning priority, then disabled.
    host.stored_plugin("cf.test.disabled.plugin.v1", "acme", 0);
    let running = host.running_plugin("cf.test.running.plugin.v1", "acme", 100);

    let selected = host
        .service()
        .resolve_plugin()
        .await
        .expect("plugin resolves");

    assert_eq!(selected, running);
}

#[tokio::test]
async fn retries_discovery_once_a_stored_plugin_registers_its_backend() {
    let host = Host::new();
    let id = host.stored_plugin("cf.test.late.plugin.v1", "acme", 10);
    let service = host.service();

    // Through the selector, which caches only a successful selection.
    let error = service
        .selector
        .get_or_init(|| service.resolve_plugin())
        .await
        .expect_err("no running plugin yet");
    assert!(
        matches!(error, DomainError::PluginNotFound { .. }),
        "{error:?}"
    );

    let backend: Arc<dyn TenantResolverPluginBackend> = Arc::new(Backend::tree());
    host.hub
        .register_scoped::<dyn TenantResolverPluginBackend>(ClientScope::gts_id(&id), backend);

    let selected = service
        .selector
        .get_or_init(|| service.resolve_plugin())
        .await
        .expect("plugin resolves");
    assert_eq!(selected.as_ref(), id);
}

#[tokio::test]
async fn a_failed_discovery_page_fails_resolution_instead_of_selecting_from_a_partial_listing() {
    let host = Host::new();
    for n in 0..60 {
        host.running_plugin(&format!("cf.test.a{n:02}.plugin.v1"), "acme", 100);
    }
    host.running_plugin("cf.test.zz.plugin.v1", "acme", 1);
    host.registry.inject(
        Fault::on(Call::List)
            .nth(2)
            .fail(CanonicalError::service_unavailable().create()),
    );
    let error = host
        .service()
        .resolve_plugin()
        .await
        .expect_err("a failed page must not select from the first page");

    assert!(
        matches!(error, DomainError::TypesRegistryUnavailable(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn no_instance_of_the_vendor_is_plugin_not_found() {
    let host = Host::new();
    host.running_plugin("cf.test.foreign.plugin.v1", "other", 0);

    let error = host
        .service()
        .resolve_plugin()
        .await
        .expect_err("no acme plugin");

    assert!(
        matches!(error, DomainError::PluginNotFound { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_host_without_the_platform_registry_api_is_registry_unavailable() {
    let service = Service::new(Arc::new(ClientHub::new()), "acme".to_owned());

    let error = service.resolve_plugin().await.expect_err("no registry");

    assert!(
        matches!(error, DomainError::TypesRegistryUnavailable(_)),
        "{error:?}"
    );
}

/// Whether `service` selects a plugin through its bounded, cached path.
async fn selected(service: &Service) -> Result<(), DomainError> {
    service.get_plugin().await.map(|_| ())
}

/// The service applies its discovery budget and maps expiry to its domain error.
#[tokio::test(start_paused = true)]
async fn a_stalled_registry_fails_the_selection_at_the_discovery_budget() {
    let host = Host::new();
    host.registry
        .inject(Fault::on(Call::List).delay(Duration::from_secs(3600)));
    let service = host.service();
    let started = tokio::time::Instant::now();

    let result = service.get_plugin().await;

    assert_eq!(started.elapsed(), DISCOVERY_BUDGET);
    assert!(matches!(
        result,
        Err(DomainError::TypesRegistryUnavailable(_))
    ));
}

/// Only an availability failure of the registry is an outage, retryable at the contract;
/// anything else it answers stays internal.
#[tokio::test]
async fn registry_failures_are_outages_only_when_retryable() {
    let refused = Catalogue::permission_denied()
        .with_reason("PLATFORM_CREDENTIAL_REFUSED")
        .create();
    for (error, outage) in [
        (CanonicalError::service_unavailable().create(), true),
        (refused, false),
        (CanonicalError::internal("corrupt page").create(), false),
    ] {
        let host = Host::new();
        host.running_plugin("cf.test.any.plugin.v1", "acme", 0);
        host.registry
            .inject(Fault::on(Call::List).fail(error.clone()));

        let result = selected(&host.service()).await;
        let summary = format!("{error:?} -> {result:?}");
        let domain_outage = matches!(result, Err(DomainError::TypesRegistryUnavailable(_)));
        let domain_internal = matches!(result, Err(DomainError::Internal(_)));
        let contract = result.err().map(DomainError::into_canonical);
        if outage {
            assert!(domain_outage, "{summary}");
            assert!(
                matches!(contract, Some(CanonicalError::ServiceUnavailable { .. })),
                "{summary} -> {contract:?}"
            );
        } else {
            assert!(domain_internal, "{summary}");
            assert!(
                matches!(contract, Some(CanonicalError::Internal { .. })),
                "{summary} -> {contract:?}"
            );
        }
    }
}

/// A host whose `acme` plugin is `backend`, and the service over it.
fn serving(backend: Arc<Backend>) -> (Host, Service) {
    let host = Host::new();
    host.running("cf.test.acme.plugin.v1", "acme", 0, backend);
    let service = host.service();
    (host, service)
}

#[tokio::test]
async fn the_six_operations_reach_the_plugin() {
    let (_host, service) = serving(Arc::new(Backend::tree()));

    let tenant = service
        .get_tenant(local(), CHILD, GetTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(tenant.tenant.parent_id, Some(ROOT));
    let root = service
        .get_root_tenant(local(), GetRootTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(root.tenant.id, ROOT);
    let tenants = service
        .get_tenants(local(), GetTenantsRequest::new(vec![ROOT, CHILD]))
        .await
        .unwrap();
    assert_eq!(tenants.tenants.len(), 2);
    let ancestors = service
        .get_ancestors(local(), CHILD, GetAncestorsOptions::new())
        .await
        .unwrap();
    assert_eq!(ancestors.ancestors.len(), 1);
    let page = service
        .get_descendants(local(), ROOT, GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    let is_ancestor = service
        .is_ancestor(local(), ROOT, CHILD, IsAncestorOptions::new())
        .await
        .unwrap();
    assert!(is_ancestor.is_ancestor);
}

#[tokio::test]
async fn a_request_out_of_bounds_is_refused_before_the_plugin() {
    let backend = Arc::new(Backend::tree());
    let (_host, service) = serving(backend.clone());
    let too_many: Vec<TenantId> = (0..=MAX_GET_TENANTS_IDS)
        .map(|n| TenantId(Uuid::from_u128(n as u128 + 10)))
        .collect();

    let err = service
        .get_tenants(local(), GetTenantsRequest::new(too_many))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
    let err = service
        .get_descendants(local(), ROOT, GetDescendantsOptions::new().with_limit(0))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
    let err = service
        .get_descendants(
            local(),
            ROOT,
            GetDescendantsOptions::new().with_cursor(
                tenant_resolver_sdk::DescendantsCursor::from_token("not-a-cursor"),
            ),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
    assert_eq!(backend.calls(), 0);
}

#[tokio::test]
async fn a_tenant_not_found_of_the_plugin_reaches_the_caller() {
    let (_host, service) = serving(Arc::new(Backend::tree()));
    let missing = TenantId(Uuid::from_u128(99));

    let err = service
        .get_tenant(local(), missing, GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(is_tenant_not_found(&err), "{err:?}");
    assert_eq!(err.resource_name(), Some(missing.to_string().as_str()));
}

#[tokio::test]
async fn a_plugin_cannot_report_an_unrelated_tenant_as_missing() {
    let (_host, service) = serving(Arc::new(Backend::failing(tenant_not_found(CHILD))));
    let errors = [
        service
            .get_tenant(local(), ROOT, GetTenantOptions::new())
            .await
            .unwrap_err(),
        service
            .get_root_tenant(local(), GetRootTenantOptions::new())
            .await
            .unwrap_err(),
        service
            .get_tenants(local(), GetTenantsRequest::new(vec![CHILD]))
            .await
            .unwrap_err(),
        service
            .get_ancestors(local(), ROOT, GetAncestorsOptions::new())
            .await
            .unwrap_err(),
        service
            .get_descendants(local(), ROOT, GetDescendantsOptions::new())
            .await
            .unwrap_err(),
        service
            .is_ancestor(
                local(),
                ROOT,
                TenantId(Uuid::from_u128(3)),
                IsAncestorOptions::new(),
            )
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    }
    for (ancestor, descendant) in [(CHILD, ROOT), (ROOT, CHILD)] {
        let err = service
            .is_ancestor(local(), ancestor, descendant, IsAncestorOptions::new())
            .await
            .unwrap_err();
        assert_eq!(
            tenant_resolver_sdk::error::not_found_tenant_id(&err),
            Some(CHILD)
        );
    }
}

#[tokio::test]
#[traced_test]
async fn a_plugin_answer_about_another_tenant_is_internal_and_logged_by_reason() {
    let (_host, service) = serving(Arc::new(Backend::answering_for(CHILD)));
    let other = TenantId(Uuid::from_u128(3));
    let errors = [
        service
            .get_tenant(local(), ROOT, GetTenantOptions::new())
            .await
            .unwrap_err(),
        service
            .get_tenants(local(), GetTenantsRequest::new(vec![ROOT, other]))
            .await
            .unwrap_err(),
        service
            .get_ancestors(local(), ROOT, GetAncestorsOptions::new())
            .await
            .unwrap_err(),
        service
            .get_descendants(local(), ROOT, GetDescendantsOptions::new())
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        assert!(!is_tenant_not_found(&err), "{err:?}");
    }
    assert!(logs_contain("reason=\"wrong_tenant\""));
    assert!(logs_contain("operation=\"get_tenant\""));

    // Asked for the child, answered for the child: accepted, alone or as a
    // part of a batch.
    service
        .get_ancestors(local(), CHILD, GetAncestorsOptions::new())
        .await
        .unwrap();
    let batch = service
        .get_tenants(local(), GetTenantsRequest::new(vec![ROOT, CHILD]))
        .await
        .unwrap();
    assert_eq!(batch.tenants.len(), 1);
    assert_eq!(batch.tenants[0].id, CHILD);
}

#[tokio::test]
#[traced_test]
async fn an_unexpected_plugin_error_is_internal_with_fixed_text_and_logged_by_reason() {
    const SECRET: &str = "postgres://admin:hunter2@db";
    let backend = Arc::new(Backend::failing(CanonicalError::internal(SECRET).create()));
    let (_host, service) = serving(backend);

    let err = service
        .get_tenant(local(), ROOT, GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    assert!(!format!("{err:?}").contains("hunter2"), "{err:?}");
    assert!(logs_contain("reason=\"plugin_error\""));
    assert!(logs_contain("operation=\"get_tenant\""));
    assert!(!logs_contain("hunter2"));
}

#[tokio::test]
async fn a_plugin_not_found_of_another_resource_is_internal() {
    let backend = Arc::new(Backend::failing(
        Catalogue::not_found("entity").with_resource("x").create(),
    ));
    let (_host, service) = serving(backend);

    let err = service
        .get_tenant(local(), ROOT, GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

#[tokio::test]
async fn a_plugin_deadline_is_internal_so_504_stays_the_calls_own() {
    let backend = Arc::new(Backend::failing(
        tenant_resolver_sdk::error::deadline_exceeded("backend took too long"),
    ));
    let (_host, service) = serving(backend);

    let err = service
        .get_root_tenant(local(), GetRootTenantOptions::new())
        .await
        .unwrap_err();

    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

#[tokio::test]
#[traced_test]
async fn a_failed_selection_is_logged_by_reason_code_and_vendor() {
    let host = Host::new();
    host.running_plugin("cf.test.foreign.plugin.v1", "other", 0);

    let err = host
        .service()
        .get_tenant(local(), ROOT, GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert!(logs_contain("reason=\"plugin_not_found\""));
    assert!(logs_contain("vendor=acme"));
}

/// Capture fields on span creation, including calls that emit no log events.
#[derive(Clone, Default)]
struct RequestSpans(Arc<Mutex<Vec<serde_json::Value>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RequestSpans {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        use tracing_subscriber::fmt::format::{FormatFields, JsonFields, Writer};

        let mut fields = String::new();
        JsonFields::new()
            .format_fields(Writer::new(&mut fields), attrs)
            .unwrap();
        let mut span: serde_json::Value = serde_json::from_str(&fields).unwrap();
        span["name"] = attrs.metadata().name().into();
        self.0.lock().unwrap().push(span);
    }

    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        assert_ne!(event.metadata().target(), "tenant_resolver.audit");
    }
}

impl RequestSpans {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        use tracing_subscriber::layer::SubscriberExt;
        tracing::subscriber::set_default(tracing_subscriber::registry().with(self.clone()))
    }

    fn get(&self, name: &str) -> serde_json::Value {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|span| span["name"] == name)
            .expect("request span")
            .clone()
    }
}

#[tokio::test]
async fn request_spans_use_effective_defaults_for_local_calls() {
    let (_host, service) = serving(Arc::new(Backend::tree()));
    let spans = RequestSpans::default();
    let _guard = spans.capture();

    service
        .get_ancestors(local(), CHILD, GetAncestorsOptions::new())
        .await
        .unwrap();
    service
        .get_descendants(local(), ROOT, GetDescendantsOptions::new())
        .await
        .unwrap();
    service
        .is_ancestor(local(), ROOT, CHILD, IsAncestorOptions::new())
        .await
        .unwrap();

    for op in ["get_ancestors", "get_descendants", "is_ancestor"] {
        let span = spans.get(op);
        assert_eq!(span["barrier_mode"], "respect");
        assert_eq!(span["caller"], "local");
    }
    assert_eq!(spans.get("get_ancestors")["tenant.id"], CHILD.to_string());
    let page = spans.get("get_descendants");
    assert_eq!(page["tenant.id"], ROOT.to_string());
    assert_eq!(page["limit"], 500);
    assert_eq!(page["status"], "all");
    assert!(page.get("max_depth").is_none());
    assert_eq!(page["has_cursor"], false);
}

#[tokio::test]
async fn request_spans_include_the_workload_and_ignore_options_without_an_extra_event() {
    let (_host, service) = serving(Arc::new(Backend::tree()));
    let peer = PlatformSecurityContext::new(PlatformIdentity::Shared {
        name: "billing-worker".to_owned(),
    });
    let spans = RequestSpans::default();
    let _guard = spans.capture();

    service
        .get_ancestors(
            peer.clone(),
            CHILD,
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();
    service
        .get_descendants(
            peer.clone(),
            ROOT,
            GetDescendantsOptions::new()
                .with_barrier_mode(BarrierMode::Ignore)
                .with_status([
                    TenantStatus::Suspended,
                    TenantStatus::Active,
                    TenantStatus::Active,
                ])
                .with_max_depth(0)
                .with_limit(10),
        )
        .await
        .unwrap();
    service
        .is_ancestor(
            peer,
            ROOT,
            CHILD,
            IsAncestorOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();

    for op in ["get_ancestors", "get_descendants", "is_ancestor"] {
        let span = spans.get(op);
        assert_eq!(span["barrier_mode"], "ignore");
        assert_eq!(span["caller"], "billing-worker");
    }
    let page = spans.get("get_descendants");
    assert_eq!(page["max_depth"], 0);
    assert_eq!(page["limit"], 10);
    assert_eq!(page["status"], "active,suspended");
    let pair = spans.get("is_ancestor");
    assert_eq!(pair["ancestor_id"], ROOT.to_string());
    assert_eq!(pair["descendant_id"], CHILD.to_string());
}

#[tokio::test]
async fn request_spans_cover_refusals_without_exposing_the_cursor() {
    let backend = Arc::new(Backend::tree());
    let (_host, service) = serving(backend.clone());
    let spans = RequestSpans::default();
    let _guard = spans.capture();
    let marker = "sensitive-cursor!";
    let err = service
        .get_descendants(
            local(),
            ROOT,
            GetDescendantsOptions::new()
                .with_barrier_mode(BarrierMode::Ignore)
                .with_cursor(tenant_resolver_sdk::DescendantsCursor::from_token(marker)),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
    assert_eq!(backend.calls(), 0);
    let page = spans.get("get_descendants");
    assert_eq!(page["has_cursor"], true);
    assert_eq!(page["barrier_mode"], "ignore");
    assert!(
        !spans
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|span| span.to_string().contains(marker))
    );
}

#[tokio::test]
async fn request_spans_describe_a_batch_without_listing_its_ids() {
    let (_host, service) = serving(Arc::new(Backend::tree()));
    let spans = RequestSpans::default();
    let _guard = spans.capture();
    service
        .get_tenants(
            local(),
            GetTenantsRequest::new(vec![ROOT, CHILD]).with_status([TenantStatus::Deleted]),
        )
        .await
        .unwrap();
    let batch = spans.get("get_tenants");
    assert_eq!(batch["ids_count"], 2);
    assert_eq!(batch["status"], "deleted");
    assert!(!batch.to_string().contains(&CHILD.to_string()));
}

#[test]
fn the_tenant_not_found_helper_is_what_the_service_compares_against() {
    assert!(is_tenant_not_found(&tenant_not_found(ROOT)));
}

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
/// `failure` once one is set, and counts the calls it receives.
#[derive(Default)]
struct Backend {
    tree: Option<TenantTree>,
    failure: Mutex<Option<CanonicalError>>,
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
        self.serve()?.get_tenant(id)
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
        self.serve()?.get_tenants(&req)
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        self.serve()?.get_ancestors(id, &options)
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.serve()?.get_descendants(id, &options)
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
    assert_eq!(page.descendants.len(), 1);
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
async fn a_plugin_deadline_is_internal_so_504_stays_the_callers() {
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

#[tokio::test]
#[traced_test]
async fn an_ignore_read_is_audited_with_the_caller() {
    let (_host, service) = serving(Arc::new(Backend::tree()));
    let peer = PlatformSecurityContext::new(PlatformIdentity::Shared {
        name: "billing-worker".to_owned(),
    });

    service
        .get_descendants(
            local(),
            ROOT,
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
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

    logs_assert(|lines: &[&str]| {
        let audit: Vec<&&str> = lines
            .iter()
            .filter(|line| line.contains("tenant_resolver.audit"))
            .collect();
        match audit.as_slice() {
            [descendants, ancestor]
                if descendants.contains("operation=\"get_descendants\"")
                    && descendants.contains("caller=\"local\"")
                    && descendants.contains(&ROOT.to_string())
                    && ancestor.contains("operation=\"is_ancestor\"")
                    && ancestor.contains("caller=\"billing-worker\"")
                    && ancestor.contains(&CHILD.to_string()) =>
            {
                Ok(())
            }
            other => Err(format!("audit lines: {other:?}")),
        }
    });
}

#[tokio::test]
#[traced_test]
async fn a_refused_ignore_read_is_still_audited() {
    let backend = Arc::new(Backend::tree());
    let (_host, service) = serving(backend.clone());

    let err = service
        .get_descendants(
            local(),
            ROOT,
            GetDescendantsOptions::new()
                .with_barrier_mode(BarrierMode::Ignore)
                .with_limit(0),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
    assert_eq!(backend.calls(), 0);
    assert!(logs_contain("tenant_resolver.audit"));
    assert!(logs_contain("operation=\"get_descendants\""));
}

#[tokio::test]
#[traced_test]
async fn a_respect_read_is_not_audited() {
    let (_host, service) = serving(Arc::new(Backend::tree()));

    service
        .get_ancestors(local(), CHILD, GetAncestorsOptions::new())
        .await
        .unwrap();
    service
        .get_descendants(local(), ROOT, GetDescendantsOptions::new())
        .await
        .unwrap();

    assert!(!logs_contain("tenant_resolver.audit"));
}

#[test]
fn the_tenant_not_found_helper_is_what_the_service_compares_against() {
    assert!(is_tenant_not_found(&tenant_not_found(ROOT)));
}

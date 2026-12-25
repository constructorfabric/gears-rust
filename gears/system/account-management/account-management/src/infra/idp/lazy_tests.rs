//! Tests for [`LazyIdpProvider`].
//!
//! Covers the contract-defining cases of the wrapper, mirroring the test shape
//! used by `authn-resolver`'s `Service`:
//!
//!   * exhaustive forwarding: all ten `IdpPluginClient` methods reach the
//!     resolved plugin rather than falling into a trait default;
//!   * happy path: vendor + scope match, forwards to the resolved
//!     plugin, second call hits the cached `gts_id` (no re-resolution).
//!   * vendor mismatch: `choose_plugin_instance` returns nothing.
//!     `required = true` surfaces `CleanFailure` (HTTP 503 at AM's
//!     boundary); `required = false` delegates to `NoopIdpProvider`
//!     (HTTP 501 `UnsupportedOperation`).
//!   * priority tiebreak within the same vendor (lower wins),
//!     proven by elimination: only the winner's scope is registered,
//!     success means the wrapper picked the winner.
//!   * catalogue advertises but scope missing: wrapper does NOT
//!     cache the partial-failure, so a subsequent call after the
//!     plugin registers (e.g. an init-order race recovers) resolves
//!     correctly. Critical for the "catalogue settles after AM init"
//!     timing the wrapper exists to handle.

use std::sync::Arc;
use toolkit_gts::gts_id;

use account_management_sdk::{
    IdpDeprovisionFailure, IdpDeprovisionTenantRequest, IdpDeprovisionUserRequest,
    IdpGetUserRequest, IdpListServiceAccountsRequest, IdpListUsersRequest, IdpNewUser,
    IdpPluginClient, IdpPluginSpecV1, IdpProvisionFailure, IdpProvisionResult,
    IdpProvisionServiceAccountRequest, IdpProvisionTenantRequest, IdpProvisionUserRequest,
    IdpRevokeServiceAccountRequest, IdpRotateServiceAccountSecretRequest,
    IdpServiceAccountCredentials, IdpServiceAccountFailure, IdpServiceAccountSummary,
    IdpTenantContext, IdpUpdateUserRequest, IdpUser, IdpUserOperationFailure, IdpUserPagination,
    IdpUserPatch,
};
use gts::GtsTypeId;
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::{LazyIdpProvider, NoopIdpProvider};

/// Build an `(instance_id, content)` pair for a synthetic `IdP`
/// plugin advertisement.
fn build_instance(
    instance_segment: &str,
    vendor: &str,
    priority: i16,
) -> (String, serde_json::Value) {
    let (id, payload) =
        PluginV1::<IdpPluginSpecV1>::build_registration(instance_segment, vendor, priority)
            .expect("build_registration must succeed for the marker spec");
    (id.as_ref().to_owned(), payload)
}

/// A platform registry holding the given advertisements.
fn registry_with(instances: Vec<(String, serde_json::Value)>) -> Arc<MockTypesRegistry> {
    let registry = Arc::new(MockTypesRegistry::new());
    for (id, content) in instances {
        registry.seed(&id, content);
    }
    registry
}

/// Synthetic `IdpProvisionTenantRequest` -- content is irrelevant,
/// the wrapper just forwards / refuses based on resolution outcome.
/// Uses the same `cf.core.am.customer.v1~` synthetic tenant type
/// `noop_tests` and the rest of the AM unit-test suite use, so the
/// test stays within the upstream-shared GTS namespace (no
/// deployment-specific identifiers leak into `gears-rust`).
fn request() -> IdpProvisionTenantRequest {
    let tenant_type = GtsTypeId::new(gts_id!("cf.core.am.tenant_type.v1~cf.core.am.customer.v1~"));
    IdpProvisionTenantRequest::new(
        Uuid::from_u128(0xC11D),
        Uuid::from_u128(0xBEEF),
        "child",
        tenant_type,
    )
}

fn ctx() -> SecurityContext {
    SecurityContext::anonymous()
}

#[derive(Default)]
struct RecordingIdpPlugin {
    calls: parking_lot::Mutex<Vec<&'static str>>,
}

impl RecordingIdpPlugin {
    fn record(&self, method: &'static str) {
        self.calls.lock().push(method);
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().clone()
    }
}

#[async_trait::async_trait]
impl IdpPluginClient for RecordingIdpPlugin {
    async fn provision_tenant(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpProvisionTenantRequest,
    ) -> Result<IdpProvisionResult, IdpProvisionFailure> {
        self.record("provision_tenant");
        Err(IdpProvisionFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn deprovision_tenant(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpDeprovisionTenantRequest,
    ) -> Result<(), IdpDeprovisionFailure> {
        self.record("deprovision_tenant");
        Err(IdpDeprovisionFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn provision_user(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpProvisionUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        self.record("provision_user");
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn deprovision_user(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpDeprovisionUserRequest,
    ) -> Result<(), IdpUserOperationFailure> {
        self.record("deprovision_user");
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn update_user(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpUpdateUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        self.record("update_user");
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn get_user(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpGetUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        self.record("get_user");
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn list_users(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpListUsersRequest,
    ) -> Result<toolkit_odata::Page<IdpUser>, IdpUserOperationFailure> {
        self.record("list_users");
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn provision_service_account(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpProvisionServiceAccountRequest,
    ) -> Result<IdpServiceAccountCredentials, IdpServiceAccountFailure> {
        self.record("provision_service_account");
        Err(IdpServiceAccountFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn rotate_service_account_secret(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpRotateServiceAccountSecretRequest,
    ) -> Result<IdpServiceAccountCredentials, IdpServiceAccountFailure> {
        self.record("rotate_service_account_secret");
        Err(IdpServiceAccountFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn revoke_service_account(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpRevokeServiceAccountRequest,
    ) -> Result<(), IdpServiceAccountFailure> {
        self.record("revoke_service_account");
        Err(IdpServiceAccountFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }

    async fn list_service_accounts(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpListServiceAccountsRequest,
    ) -> Result<Vec<IdpServiceAccountSummary>, IdpServiceAccountFailure> {
        self.record("list_service_accounts");
        Err(IdpServiceAccountFailure::UnsupportedOperation {
            detail: "recorded".into(),
        })
    }
}

#[tokio::test]
async fn forwards_every_idp_trait_method_to_the_resolved_plugin() {
    let (gts_id, instance) = build_instance("cf.builtin.lazy_all.plugin.v1", "cf", 100);
    let registry = registry_with(vec![(gts_id.clone(), instance)]);
    let hub = Arc::new(ClientHub::new());
    let recorder = Arc::new(RecordingIdpPlugin::default());
    let plugin: Arc<dyn IdpPluginClient> = recorder.clone();
    hub.register_scoped::<dyn IdpPluginClient>(ClientScope::gts_id(&gts_id), plugin);
    let lazy = LazyIdpProvider::new(hub, registry, "cf".into(), true);
    let security = ctx();
    let tenant_context = || {
        IdpTenantContext::new(
            Uuid::from_u128(0xC11D),
            "child",
            GtsTypeId::new(gts_id!("cf.core.am.tenant_type.v1~cf.core.am.customer.v1~")),
            None,
        )
    };
    let user_id = Uuid::from_u128(0xA11CE);

    drop(lazy.provision_tenant(&security, &request()).await);
    drop(
        lazy.deprovision_tenant(
            &security,
            &IdpDeprovisionTenantRequest::new(tenant_context()),
        )
        .await,
    );
    drop(
        lazy.provision_user(
            &security,
            &IdpProvisionUserRequest::new(tenant_context(), IdpNewUser::new("alice")),
        )
        .await,
    );
    drop(
        lazy.deprovision_user(
            &security,
            &IdpDeprovisionUserRequest::new(tenant_context(), user_id),
        )
        .await,
    );
    drop(
        lazy.update_user(
            &security,
            &IdpUpdateUserRequest::new(
                tenant_context(),
                user_id,
                IdpUserPatch::new().with_email(Some("alice@example.com".into())),
            ),
        )
        .await,
    );
    drop(
        lazy.get_user(
            &security,
            &IdpGetUserRequest::new(tenant_context(), user_id),
        )
        .await,
    );
    drop(
        lazy.list_users(
            &security,
            &IdpListUsersRequest::new(tenant_context(), IdpUserPagination::default()),
        )
        .await,
    );
    drop(
        lazy.provision_service_account(
            &security,
            &IdpProvisionServiceAccountRequest::new(
                tenant_context(),
                "ci".into(),
                vec!["read".into()],
            ),
        )
        .await,
    );
    drop(
        lazy.rotate_service_account_secret(
            &security,
            &IdpRotateServiceAccountSecretRequest::new(tenant_context(), "svc-ci".into()),
        )
        .await,
    );
    drop(
        lazy.revoke_service_account(
            &security,
            &IdpRevokeServiceAccountRequest::new(tenant_context(), "svc-ci".into()),
        )
        .await,
    );
    drop(
        lazy.list_service_accounts(
            &security,
            &IdpListServiceAccountsRequest::new(tenant_context()),
        )
        .await,
    );

    assert_eq!(
        recorder.calls(),
        vec![
            "provision_tenant",
            "deprovision_tenant",
            "provision_user",
            "deprovision_user",
            "update_user",
            "get_user",
            "list_users",
            "provision_service_account",
            "rotate_service_account_secret",
            "revoke_service_account",
            "list_service_accounts",
        ]
    );
}

#[tokio::test]
async fn resolves_and_forwards_when_vendor_matches() {
    let (gts_id, instance) = build_instance("cf.builtin.lazy_idp_test.plugin.v1", "cf", 100);
    let registry = registry_with(vec![(gts_id.clone(), instance)]);
    let hub = Arc::new(ClientHub::new());
    let plugin: Arc<dyn IdpPluginClient> = Arc::new(NoopIdpProvider);
    hub.register_scoped::<dyn IdpPluginClient>(ClientScope::gts_id(&gts_id), plugin);

    let lazy = LazyIdpProvider::new(Arc::clone(&hub), registry.clone(), "cf".into(), true);

    // First call resolves and forwards. NoopIdpProvider returns
    // `UnsupportedOperation` from the trait default — that's the
    // marker that the wrapper successfully forwarded (rather than
    // surfacing the wrapper's own "not resolved" CleanFailure shape).
    let err = lazy
        .provision_tenant(&ctx(), &request())
        .await
        .expect_err("NoopIdpProvider returns UnsupportedOperation");
    assert_eq!(err.as_metric_label(), "unsupported_operation");

    // Cache pin: registry should have been queried exactly once (the
    // `GtsPluginSelector` caches the gts_id on Ok).
    let queries_before = registry.calls(Call::List);
    drop(lazy.provision_tenant(&ctx(), &request()).await);
    assert_eq!(
        registry.calls(Call::List),
        queries_before,
        "second call MUST hit the cached gts_id; no additional list_instances"
    );
}

#[tokio::test]
async fn surfaces_clean_failure_when_required_and_vendor_misses() {
    // Catalogue advertises a `cf` plugin, but we asked for a
    // different vendor. `choose_plugin_instance` returns nothing;
    // wrapper with `required = true` surfaces `CleanFailure`
    // (HTTP 503 at the AM boundary, retryable). Vendor name is a
    // deployment-shaped string -- the test uses `alt-vendor` so the
    // upstream test never references any specific downstream IdP
    // plugin's vendor identifier.
    let (id, instance) = build_instance("cf.builtin.lazy_idp_test.plugin.v1", "cf", 100);
    let registry = registry_with(vec![(id, instance)]);
    let hub = Arc::new(ClientHub::new());

    let lazy = LazyIdpProvider::new(hub, registry, "alt-vendor".into(), true);

    let err = lazy
        .provision_tenant(&ctx(), &request())
        .await
        .expect_err("required + vendor miss MUST error");
    assert_eq!(
        err.as_metric_label(),
        "clean_failure",
        "required + unresolvable must map to CleanFailure (HTTP 503), got: {err:?}"
    );
    assert!(
        err.detail().contains("alt-vendor"),
        "error detail should mention the configured vendor: {}",
        err.detail()
    );
}

#[tokio::test]
async fn falls_back_to_noop_when_not_required_and_vendor_misses() {
    // Same setup, but `required = false` — wrapper delegates to
    // NoopIdpProvider which surfaces UnsupportedOperation
    // (HTTP 501, permanent, distinct from the 503 retryable shape).
    let (id, instance) = build_instance("cf.builtin.lazy_idp_test.plugin.v1", "cf", 100);
    let registry = registry_with(vec![(id, instance)]);
    let hub = Arc::new(ClientHub::new());

    let lazy = LazyIdpProvider::new(hub, registry, "alt-vendor".into(), false);

    let err = lazy
        .provision_tenant(&ctx(), &request())
        .await
        .expect_err("noop fallback still returns Unsupported");
    assert_eq!(
        err.as_metric_label(),
        "unsupported_operation",
        "non-required fallback must map through NoopIdpProvider -> UnsupportedOperation"
    );
}

#[tokio::test]
async fn priority_tiebreak_within_same_vendor_lower_wins() {
    // Two running cf-vendor instances. The winner (priority=50) forwards
    // to `NoopIdpProvider` (UnsupportedOperation); the loser records
    // every call it receives and must receive none.
    let (winner_id, winner_inst) = build_instance("cf.builtin.lazy_first.plugin.v1", "cf", 50);
    let (loser_id, loser_inst) = build_instance("cf.builtin.lazy_second.plugin.v1", "cf", 100);
    let registry = registry_with(vec![
        (winner_id.clone(), winner_inst),
        (loser_id.clone(), loser_inst),
    ]);
    let hub = Arc::new(ClientHub::new());
    let plugin: Arc<dyn IdpPluginClient> = Arc::new(NoopIdpProvider);
    hub.register_scoped::<dyn IdpPluginClient>(ClientScope::gts_id(&winner_id), plugin);
    let loser = Arc::new(RecordingIdpPlugin::default());
    let loser_plugin: Arc<dyn IdpPluginClient> = loser.clone();
    hub.register_scoped::<dyn IdpPluginClient>(ClientScope::gts_id(&loser_id), loser_plugin);

    let lazy = LazyIdpProvider::new(hub, registry, "cf".into(), true);
    let err = lazy
        .provision_tenant(&ctx(), &request())
        .await
        .expect_err("forwarded to NoopIdpProvider winner");
    assert_eq!(
        err.as_metric_label(),
        "unsupported_operation",
        "winner forwarded → trait default UnsupportedOperation; got {err:?}"
    );
    assert!(
        loser.calls().is_empty(),
        "the lower-priority plugin is not called"
    );
}

#[tokio::test]
async fn does_not_cache_resolution_failure_so_late_registration_recovers() {
    // Init-order race scenario: AM `Gear::init` constructs the
    // wrapper before the plugin's scoped registration appears. The
    // first call resolves the catalogue (success — instance is
    // there) but the scoped `try_get_scoped` returns None. The
    // wrapper MUST NOT cache the partial-failure: when the plugin
    // later registers, the next call must resolve correctly.
    //
    // Pin: register scope AFTER first call, second call succeeds.
    let (gts_id, instance) = build_instance("cf.builtin.lazy_late.plugin.v1", "cf", 100);
    let registry = registry_with(vec![(gts_id.clone(), instance)]);
    let hub = Arc::new(ClientHub::new());
    let lazy = LazyIdpProvider::new(Arc::clone(&hub), registry, "cf".into(), true);

    // First call: catalogue resolves but no scope, so CleanFailure.
    let err = lazy
        .provision_tenant(&ctx(), &request())
        .await
        .expect_err("no scoped registration yet -> CleanFailure");
    assert_eq!(err.as_metric_label(), "clean_failure");

    // Plugin registers late.
    let plugin: Arc<dyn IdpPluginClient> = Arc::new(NoopIdpProvider);
    hub.register_scoped::<dyn IdpPluginClient>(ClientScope::gts_id(&gts_id), plugin);

    // Second call: forwards (UnsupportedOperation from Noop default).
    let err2 = lazy
        .provision_tenant(&ctx(), &request())
        .await
        .expect_err("forwarded after late registration");
    assert_eq!(
        err2.as_metric_label(),
        "unsupported_operation",
        "wrapper MUST retry resolution after partial failure recovered"
    );
}

#[tokio::test]
async fn skips_a_stored_instance_whose_plugin_is_not_running() {
    // An earlier boot published a winning instance; its plugin is disabled
    // now, so only the running one is a candidate.
    let (stale_id, stale) = build_instance("cf.builtin.lazy_stale.plugin.v1", "cf", 0);
    let (running_id, running) = build_instance("cf.builtin.lazy_running.plugin.v1", "cf", 100);
    let registry = registry_with(vec![(stale_id, stale), (running_id.clone(), running)]);
    let hub = Arc::new(ClientHub::new());
    let plugin: Arc<dyn IdpPluginClient> = Arc::new(NoopIdpProvider);
    hub.register_scoped::<dyn IdpPluginClient>(ClientScope::gts_id(&running_id), plugin);

    let lazy = LazyIdpProvider::new(hub, registry, "cf".into(), true);
    let err = lazy
        .provision_tenant(&ctx(), &request())
        .await
        .expect_err("forwarded to the running plugin");
    assert_eq!(
        err.as_metric_label(),
        "unsupported_operation",
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_failed_discovery_page_is_unresolvable_not_a_partial_selection() {
    let mut instances = Vec::new();
    for n in 0..60 {
        instances.push(build_instance(
            &format!("cf.builtin.lazy_a{n:02}.plugin.v1"),
            "cf",
            100,
        ));
    }
    let (winner_id, winner) = build_instance("cf.builtin.lazy_zz.plugin.v1", "cf", 1);
    instances.push((winner_id, winner));
    let hub = Arc::new(ClientHub::new());
    for (id, _) in &instances {
        let plugin: Arc<dyn IdpPluginClient> = Arc::new(NoopIdpProvider);
        hub.register_scoped::<dyn IdpPluginClient>(ClientScope::gts_id(id), plugin);
    }
    let registry = registry_with(instances);
    registry.inject(
        Fault::on(Call::List)
            .nth(2)
            .fail(CanonicalError::service_unavailable().create()),
    );

    let lazy = LazyIdpProvider::new(hub, registry, "cf".into(), true);
    let err = lazy
        .provision_tenant(&ctx(), &request())
        .await
        .expect_err("a failed page leaves the plugin unresolved");
    assert_eq!(err.as_metric_label(), "clean_failure", "got {err:?}");
}

/// A required plugin that is not there yet is an outage for the point
/// read, not an absent user.
#[tokio::test]
async fn get_user_without_a_required_plugin_is_unavailable() {
    let lazy = LazyIdpProvider::new(
        Arc::new(ClientHub::new()),
        registry_with(Vec::new()),
        "cf".into(),
        true,
    );
    let req = IdpGetUserRequest::new(
        IdpTenantContext::new(
            Uuid::from_u128(0xC11D),
            "child",
            GtsTypeId::new(gts_id!("cf.core.am.tenant_type.v1~cf.core.am.customer.v1~")),
            None,
        ),
        Uuid::from_u128(0xA11CE),
    );

    let err = lazy
        .get_user(&ctx(), &req)
        .await
        .expect_err("no plugin resolves");
    assert!(
        matches!(err, IdpUserOperationFailure::Unavailable { .. }),
        "{err:?}"
    );
}

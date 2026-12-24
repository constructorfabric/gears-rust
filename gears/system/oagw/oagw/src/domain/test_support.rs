//! Test utilities for CP and DP integration tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::TokenCacheConfig;
use crate::domain::circuit_breaker::CircuitBreakers;
use crate::domain::services::{
    ControlPlaneService, ControlPlaneServiceImpl, DataPlaneService, EndpointSelector,
    ServiceGatewayClientV1Facade,
};
use crate::domain::ssrf::SsrfGuard;
use crate::infra::proxy::DataPlaneServiceImpl;
use crate::infra::proxy::streaming::StreamShutdown;
use crate::infra::storage::{InMemoryRouteRepo, InMemoryUpstreamRepo};
use async_trait::async_trait;
use authz_resolver_sdk::{
    AuthZResolverApi, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
    PolicyEnforcer,
};
use credstore_sdk::CredStoreClientV2;
use oagw_sdk::api::ServiceGatewayClientV1;
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsResponse,
    GetTenantsOptions, IsAncestorOptions, TenantId, TenantInfo, TenantRef, TenantResolverClient,
    TenantResolverError, TenantStatus,
};
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit::client_hub::ClientHub;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

/// Build an allow-all `PolicyEnforcer` for tests.
pub fn allow_all_enforcer() -> PolicyEnforcer {
    PolicyEnforcer::new(Arc::new(MockAuthZResolverClient))
}

/// Install the process-wide rustls `CryptoProvider` if none is set yet
/// (idempotent). Tests skip the runtime bootstrap that installs it, and TLS
/// configs fail closed without one under `fips`.
pub fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        toolkit::bootstrap::init_crypto_provider().expect("crypto provider initialization");
    }
}

/// Build a self-signed `rustls::ServerConfig` for localhost / 127.0.0.1.
///
/// Installs the process-wide rustls `CryptoProvider` if none is set yet
/// (idempotent), then generates a self-signed certificate via `rcgen` and
/// builds a `ServerConfig` with `builder_with_provider`.
pub fn test_server_config() -> rustls::ServerConfig {
    use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    ensure_crypto_provider();

    let subject_alt_names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let cert = rcgen::generate_simple_self_signed(subject_alt_names).expect("cert generation");

    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        cert.signing_key.serialize_der().to_vec(),
    ));

    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .expect("no rustls CryptoProvider installed");

    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .expect("TLS ServerConfig")
}

/// Mock AuthZ resolver that always allows access for testing.
struct MockAuthZResolverClient;

/// Always returns `Allow` so tests that do not care about authorization pass by default.
#[async_trait]
impl AuthZResolverApi for MockAuthZResolverClient {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        _request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: Vec::new(),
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

/// Mock AuthZ resolver that always denies access for testing.
pub struct DenyingAuthZResolverClient;

#[async_trait]
impl AuthZResolverApi for DenyingAuthZResolverClient {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        _request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(EvaluationResponse {
            decision: false,
            context: EvaluationResponseContext {
                constraints: Vec::new(),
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

/// Records all evaluation requests for post-hoc inspection.
/// Configurable decision (default: allow).
pub struct CapturingAuthZResolverClient {
    pub requests: Arc<Mutex<Vec<EvaluationRequest>>>,
    decision: bool,
}

impl CapturingAuthZResolverClient {
    /// Create a new allowing [`CapturingAuthZResolverClient`].
    pub fn new() -> Self {
        Self {
            requests: Arc::new(Mutex::new(vec![])),
            decision: true,
        }
    }

    /// Create a denying variant that records requests and returns `Deny`.
    pub fn denying() -> Self {
        Self {
            decision: false,
            ..Self::new()
        }
    }

    /// Return a snapshot of all recorded evaluation requests.
    pub fn recorded(&self) -> Vec<EvaluationRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Default for CapturingAuthZResolverClient {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AuthZResolverApi for CapturingAuthZResolverClient {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        self.requests.lock().unwrap().push(request);
        Ok(EvaluationResponse {
            decision: self.decision,
            context: EvaluationResponseContext {
                constraints: Vec::new(),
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

// The `CredStoreClientV2` test double is centralized in the SDK
// (`credstore_sdk::test_util`, behind its `test-util` feature) so every gear
// shares one configurable mock instead of hand-rolling its own. Modes:
// `empty()` (all `get` → None), `with_secrets(..)` (keyed store),
// `returning_raw_value(..)` (any ref → fixed bytes, e.g. non-UTF-8),
// `always_failing()` (every op → `Internal`).
pub use credstore_sdk::test_util::MockCredStoreClient;

/// Re-export for tests that need a `CredStoreClientV2` mock.
pub use MockCredStoreClient as TestCredStoreClient;

#[cfg(test)]
/// Metrics that keep only what the registry reconcile and the Control Plane
/// record.
#[derive(Default)]
pub struct ProvisioningMetrics {
    /// `(kind, reason)` per skipped or kept instance, in order.
    pub failures: std::sync::Mutex<Vec<(String, String)>>,
    /// Run outcomes, in order.
    pub runs: std::sync::Mutex<Vec<String>>,
    /// `(alias, outcome)` per withheld ancestor credential, in order.
    pub withheld: std::sync::Mutex<Vec<(String, &'static str)>>,
}

#[cfg(test)]
impl ProvisioningMetrics {
    /// The recorded `(kind, reason)` pairs, sorted.
    pub fn failures(&self) -> Vec<(String, String)> {
        let mut failures = self.failures.lock().unwrap().clone();
        failures.sort();
        failures
    }
}

#[cfg(test)]
impl crate::domain::ports::OagwMetricsPort for ProvisioningMetrics {
    fn record_request(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: u16,
        _: Option<crate::domain::plugin::credentials::CredentialMode>,
    ) {
    }
    fn record_error(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<crate::domain::plugin::credentials::CredentialMode>,
    ) {
    }
    fn record_request_duration_seconds(&self, _: &str, _: &str, _: &str, _: f64) {}
    fn increment_in_flight(&self, _: &str) {}
    fn decrement_in_flight(&self, _: &str) {}
    fn record_rate_limit_exceeded(
        &self,
        _: &str,
        _: &str,
        _: crate::domain::ports::metric_labels::RateLimitBucket,
    ) {
    }
    fn record_rate_limit_usage_ratio(
        &self,
        _: &str,
        _: &str,
        _: crate::domain::ports::metric_labels::RateLimitBucket,
        _: f64,
    ) {
    }
    fn increment_active_websocket_sessions(&self, _: &str) {}
    fn decrement_active_websocket_sessions(&self, _: &str) {}
    fn record_websocket_session_duration_seconds(
        &self,
        _: &str,
        _: crate::domain::ports::metric_labels::StreamOutcome,
        _: f64,
    ) {
    }
    fn record_stream_duration_seconds(
        &self,
        _: &str,
        _: &str,
        _: crate::domain::ports::metric_labels::StreamOutcome,
        _: f64,
    ) {
    }
    fn record_rate_limit_sweep(&self, _: u64, _: u64) {}
    fn record_registry_provisioning_failure(&self, kind: &str, reason: &str) {
        self.failures
            .lock()
            .unwrap()
            .push((kind.to_owned(), reason.to_owned()));
    }
    fn record_registry_provisioning_run(&self, outcome: &str) {
        self.runs.lock().unwrap().push(outcome.to_owned());
    }
    fn record_credential_withheld(&self, host: &str, outcome: &'static str) {
        self.withheld
            .lock()
            .unwrap()
            .push((host.to_owned(), outcome));
    }
    fn record_proxy_cache_lookup(
        &self,
        _: crate::domain::ports::metric_labels::CacheMap,
        _: crate::domain::ports::metric_labels::CacheLookup,
    ) {
    }
    fn record_proxy_cache_entries(&self, _: crate::domain::ports::metric_labels::CacheMap, _: u64) {
    }
    fn record_proxy_cache_evictions(
        &self,
        _: crate::domain::ports::metric_labels::CacheMap,
        _: crate::domain::ports::metric_labels::CacheEviction,
        _: u64,
    ) {
    }
    fn record_proxy_cache_change(&self, _: &str) {}
    fn record_proxy_cache_flush(&self, _: &str) {}
    fn record_proxy_cache_load_discarded(&self, _: crate::domain::ports::metric_labels::CacheMap) {}
    fn record_proxy_cache_stale_served(
        &self,
        _: crate::domain::ports::metric_labels::CacheMap,
        _: crate::domain::ports::metric_labels::CacheStale,
    ) {
    }
    fn record_proxy_cache_publish_failures(&self, _: &str, _: u64) {}
}

#[cfg(test)]
/// A credential store answering every call with one error.
pub struct ErroringCredStore(pub fn() -> CanonicalError);

#[cfg(test)]
#[async_trait]
impl CredStoreClientV2 for ErroringCredStore {
    async fn get_record(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
    ) -> Result<Option<credstore_sdk::Credential>, CanonicalError> {
        Err((self.0)())
    }
    async fn get_secret(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
    ) -> Result<Option<credstore_sdk::Secret>, CanonicalError> {
        Err((self.0)())
    }
    async fn get_secret_within(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
        _bound: credstore_sdk::TenantId,
    ) -> Result<Option<credstore_sdk::Secret>, CanonicalError> {
        Err((self.0)())
    }
    async fn put(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
        _write: credstore_sdk::CredentialWrite,
        _precondition: credstore_sdk::PutPrecondition,
    ) -> Result<credstore_sdk::PutOutcome, CanonicalError> {
        Err((self.0)())
    }
    async fn patch(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
        _patch: credstore_sdk::CredentialPatch,
        _precondition: credstore_sdk::WritePrecondition,
    ) -> Result<credstore_sdk::Validator, CanonicalError> {
        Err((self.0)())
    }
    async fn delete(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
        _precondition: credstore_sdk::WritePrecondition,
    ) -> Result<(), CanonicalError> {
        Err((self.0)())
    }
    async fn list(
        &self,
        _ctx: &SecurityContext,
        _query: &toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<credstore_sdk::Credential>, CanonicalError> {
        Err((self.0)())
    }
    async fn list_secrets(
        &self,
        _ctx: &SecurityContext,
        _query: &toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<credstore_sdk::SecretListItem>, CanonicalError> {
        Err((self.0)())
    }
}

#[cfg(test)]
/// A credential store that never answers.
pub struct StalledCredStore;

#[cfg(test)]
#[async_trait]
impl CredStoreClientV2 for StalledCredStore {
    async fn get_record(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
    ) -> Result<Option<credstore_sdk::Credential>, CanonicalError> {
        std::future::pending().await
    }
    async fn get_secret(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
    ) -> Result<Option<credstore_sdk::Secret>, CanonicalError> {
        std::future::pending().await
    }
    async fn get_secret_within(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
        _bound: credstore_sdk::TenantId,
    ) -> Result<Option<credstore_sdk::Secret>, CanonicalError> {
        std::future::pending().await
    }
    async fn put(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
        _write: credstore_sdk::CredentialWrite,
        _precondition: credstore_sdk::PutPrecondition,
    ) -> Result<credstore_sdk::PutOutcome, CanonicalError> {
        std::future::pending().await
    }
    async fn patch(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
        _patch: credstore_sdk::CredentialPatch,
        _precondition: credstore_sdk::WritePrecondition,
    ) -> Result<credstore_sdk::Validator, CanonicalError> {
        std::future::pending().await
    }
    async fn delete(
        &self,
        _ctx: &SecurityContext,
        _key: &credstore_sdk::SecretRef,
        _precondition: credstore_sdk::WritePrecondition,
    ) -> Result<(), CanonicalError> {
        std::future::pending().await
    }
    async fn list(
        &self,
        _ctx: &SecurityContext,
        _query: &toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<credstore_sdk::Credential>, CanonicalError> {
        std::future::pending().await
    }
    async fn list_secrets(
        &self,
        _ctx: &SecurityContext,
        _query: &toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<credstore_sdk::SecretListItem>, CanonicalError> {
        std::future::pending().await
    }
}

/// Canonical errors as the credential store gear emits them, for the doubles
/// that fail on purpose.
#[cfg(test)]
pub(crate) mod cs_error {
    use std::time::Duration;

    use credstore_sdk::{field, reason};
    use toolkit_canonical_errors::{CanonicalError, resource_error};

    #[resource_error(gts_id!("cf.core.credstore.credential.v1~"))]
    struct CredentialScope;

    pub(crate) fn not_found() -> CanonicalError {
        CredentialScope::not_found("credential not found")
            .with_resource("credential")
            .create()
    }

    pub(crate) fn permission_denied() -> CanonicalError {
        CredentialScope::permission_denied()
            .with_reason(reason::permission_denied::ACCESS_DENIED)
            .create()
    }

    pub(crate) fn invalid_ref(detail: &str) -> CanonicalError {
        CredentialScope::invalid_argument()
            .with_field_violation("reference", detail, field::INVALID_SECRET_REF)
            .create()
    }

    pub(crate) fn bound_not_on_chain() -> CanonicalError {
        CredentialScope::invalid_argument()
            .with_field_violation(
                "bound",
                "the bound is not on the caller's chain",
                field::BOUND_NOT_ON_CHAIN,
            )
            .create()
    }

    pub(crate) fn secret_expired() -> CanonicalError {
        CredentialScope::failed_precondition()
            .with_precondition_violation(
                "secret",
                "the credential's secret has expired",
                reason::failed_precondition::SECRET_EXPIRED,
            )
            .create()
    }

    pub(crate) fn owner_above_bound() -> CanonicalError {
        CredentialScope::failed_precondition()
            .with_precondition_violation(
                "secret",
                "the value belongs to a tenant above the bound",
                reason::failed_precondition::OWNER_ABOVE_BOUND,
            )
            .create()
    }

    pub(crate) fn unsupported_transition() -> CanonicalError {
        CredentialScope::failed_precondition()
            .with_precondition_violation(
                "sharing",
                "d",
                reason::failed_precondition::UNSUPPORTED_TRANSITION,
            )
            .create()
    }

    pub(crate) fn precondition_failed() -> CanonicalError {
        CredentialScope::aborted("credential version precondition failed")
            .with_reason(reason::aborted::OPTIMISTIC_LOCK_FAILURE)
            .create()
    }

    pub(crate) fn type_conflict() -> CanonicalError {
        CredentialScope::aborted("type differs")
            .with_reason(reason::aborted::TYPE_IMMUTABLE)
            .create()
    }

    pub(crate) fn already_exists() -> CanonicalError {
        CredentialScope::already_exists("credential already exists")
            .with_resource("credential")
            .create()
    }

    pub(crate) fn unavailable(detail: &str, retry_after: Option<Duration>) -> CanonicalError {
        let mut builder = CanonicalError::service_unavailable().with_detail(detail);
        if let Some(retry_after) = retry_after {
            builder = builder.with_retry_after_seconds(retry_after.as_secs());
        }
        builder.create()
    }

    pub(crate) fn internal(detail: &str) -> CanonicalError {
        CanonicalError::internal(detail).create()
    }
}

#[cfg(test)]
/// A tenant resolver that refuses OAGW itself (`Unauthorized`) on every
/// call, as a misconfigured resolver client would.
pub struct UnauthorizedTenantResolver;

#[cfg(test)]
#[async_trait]
impl TenantResolverClient for UnauthorizedTenantResolver {
    async fn get_tenant(
        &self,
        _ctx: &SecurityContext,
        _id: TenantId,
    ) -> Result<TenantInfo, TenantResolverError> {
        Err(TenantResolverError::Unauthorized)
    }
    async fn get_root_tenant(
        &self,
        _ctx: &SecurityContext,
    ) -> Result<TenantInfo, TenantResolverError> {
        Err(TenantResolverError::Unauthorized)
    }
    async fn get_tenants(
        &self,
        _ctx: &SecurityContext,
        _ids: &[TenantId],
        _options: &GetTenantsOptions,
    ) -> Result<Vec<TenantInfo>, TenantResolverError> {
        Err(TenantResolverError::Unauthorized)
    }
    async fn get_ancestors(
        &self,
        _ctx: &SecurityContext,
        _id: TenantId,
        _options: &GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, TenantResolverError> {
        Err(TenantResolverError::Unauthorized)
    }
    async fn get_descendants(
        &self,
        _ctx: &SecurityContext,
        _id: TenantId,
        _options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsResponse, TenantResolverError> {
        Err(TenantResolverError::Unauthorized)
    }
    async fn is_ancestor(
        &self,
        _ctx: &SecurityContext,
        _ancestor_id: TenantId,
        _descendant_id: TenantId,
        _options: &IsAncestorOptions,
    ) -> Result<bool, TenantResolverError> {
        Err(TenantResolverError::Unauthorized)
    }
}

/// Mock `TenantResolverClient` for tests.
///
/// By default operates in single-tenant mode: every tenant is a root with no
/// ancestors and no descendants.  Use [`MockTenantResolverClient::with_hierarchy`]
/// to configure a parent→child chain for hierarchy tests.
pub struct MockTenantResolverClient {
    /// Map from tenant_id → (TenantInfo, ordered ancestors [parent..root]).
    tenants: HashMap<TenantId, (TenantInfo, Vec<TenantRef>)>,
    /// How many calls it answered, of any method.
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl MockTenantResolverClient {
    /// Create a single-tenant resolver: any tenant_id is treated as a root
    /// tenant with no ancestors.
    pub fn single_tenant() -> Self {
        Self::from_tenants(HashMap::new())
    }

    fn from_tenants(tenants: HashMap<TenantId, (TenantInfo, Vec<TenantRef>)>) -> Self {
        Self {
            tenants,
            calls: Arc::default(),
        }
    }

    /// A counter of the calls this resolver answers, of any method; take it
    /// before handing the resolver over.
    pub fn calls(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.calls)
    }

    /// Add `child` under `parent`, which must already be configured. Its
    /// ancestors are `parent` and the parent's ancestors.
    #[must_use]
    pub fn with_child(mut self, child: TenantId, parent: TenantId) -> Self {
        let (parent_info, parent_ancestors) = self
            .tenants
            .get(&parent)
            .cloned()
            .unwrap_or_else(|| panic!("with_child: parent {parent} is not configured"));
        let info = TenantInfo {
            id: child,
            name: format!("tenant-{}", &child.to_string()[..8]),
            status: TenantStatus::Active,
            tenant_type: None,
            parent_id: Some(parent),
            self_managed: false,
        };
        let mut ancestors = vec![TenantRef::from(parent_info)];
        ancestors.extend(parent_ancestors);
        self.tenants.insert(child, (info, ancestors));
        self
    }

    /// Create a resolver where `parent` has multiple direct `children`.
    ///
    /// Each child sees `[parent]` as its ancestor chain. Parent has no
    /// ancestors (it's the root).
    pub fn with_siblings(parent: TenantId, children: Vec<TenantId>) -> Self {
        let mut tenants = HashMap::new();
        let parent_info = TenantInfo {
            id: parent,
            name: format!("tenant-{}", &parent.to_string()[..8]),
            status: TenantStatus::Active,
            tenant_type: None,
            parent_id: None,
            self_managed: false,
        };
        tenants.insert(parent, (parent_info, vec![]));
        for &child in &children {
            let info = TenantInfo {
                id: child,
                name: format!("tenant-{}", &child.to_string()[..8]),
                status: TenantStatus::Active,
                tenant_type: None,
                parent_id: Some(parent),
                self_managed: false,
            };
            let ancestors = vec![TenantRef {
                id: parent,
                status: TenantStatus::Active,
                tenant_type: None,
                parent_id: None,
                self_managed: false,
            }];
            tenants.insert(child, (info, ancestors));
        }
        Self::from_tenants(tenants)
    }

    /// Create a resolver with two independent trees (separate roots).
    ///
    /// Each root has its own set of direct children. The trees share no
    /// ancestry. Used for testing cross-tree isolation.
    pub fn with_two_trees(
        root_a: TenantId,
        children_a: Vec<TenantId>,
        root_b: TenantId,
        children_b: Vec<TenantId>,
    ) -> Self {
        let mut resolver = Self::with_siblings(root_a, children_a);
        let parent_info = TenantInfo {
            id: root_b,
            name: format!("tenant-{}", &root_b.to_string()[..8]),
            status: TenantStatus::Active,
            tenant_type: None,
            parent_id: None,
            self_managed: false,
        };
        resolver.tenants.insert(root_b, (parent_info, vec![]));
        for &child in &children_b {
            let info = TenantInfo {
                id: child,
                name: format!("tenant-{}", &child.to_string()[..8]),
                status: TenantStatus::Active,
                tenant_type: None,
                parent_id: Some(root_b),
                self_managed: false,
            };
            let ancestors = vec![TenantRef {
                id: root_b,
                status: TenantStatus::Active,
                tenant_type: None,
                parent_id: None,
                self_managed: false,
            }];
            resolver.tenants.insert(child, (info, ancestors));
        }
        resolver
    }

    /// Create a resolver with an explicit hierarchy.
    ///
    /// `chain` is ordered root-first: `[root, parent, child]`.  Each entry
    /// gets ancestors derived automatically from its position in the chain.
    pub fn with_hierarchy(chain: Vec<TenantId>) -> Self {
        let mut tenants = HashMap::new();
        for (i, &id) in chain.iter().enumerate() {
            let parent_id = if i == 0 { None } else { Some(chain[i - 1]) };
            let info = TenantInfo {
                id,
                name: format!("tenant-{}", &id.to_string()[..8]),
                status: TenantStatus::Active,
                tenant_type: None,
                parent_id,
                self_managed: false,
            };
            // Ancestors for this tenant: walk backwards from parent to root.
            let ancestors: Vec<TenantRef> = (0..i)
                .rev()
                .map(|j| {
                    let anc_id = chain[j];
                    let anc_parent = if j == 0 { None } else { Some(chain[j - 1]) };
                    TenantRef {
                        id: anc_id,
                        status: TenantStatus::Active,
                        tenant_type: None,
                        parent_id: anc_parent,
                        self_managed: false,
                    }
                })
                .collect();
            tenants.insert(id, (info, ancestors));
        }
        Self::from_tenants(tenants)
    }

    /// Add `child` under `parent`, which must already be known.
    pub fn add_child(&mut self, parent: TenantId, child: TenantId) {
        let Some((parent_info, parent_ancestors)) = self.tenants.get(&parent).cloned() else {
            panic!("add_child: unknown parent {parent}");
        };
        let mut ancestors = vec![TenantRef::from(parent_info)];
        ancestors.extend(parent_ancestors);
        let info = TenantInfo {
            id: child,
            name: format!("tenant-{}", &child.to_string()[..8]),
            status: TenantStatus::Active,
            tenant_type: None,
            parent_id: Some(parent),
            self_managed: false,
        };
        self.tenants.insert(child, (info, ancestors));
    }
}

#[async_trait]
impl TenantResolverClient for MockTenantResolverClient {
    async fn get_tenant(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
    ) -> Result<TenantInfo, TenantResolverError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some((info, _)) = self.tenants.get(&id) {
            return Ok(info.clone());
        }
        // Single-tenant fallback: synthesize a root tenant.
        Ok(TenantInfo {
            id,
            name: format!("tenant-{}", &id.to_string()[..8]),
            status: TenantStatus::Active,
            tenant_type: None,
            parent_id: None,
            self_managed: false,
        })
    }

    async fn get_root_tenant(
        &self,
        _ctx: &SecurityContext,
    ) -> Result<TenantInfo, TenantResolverError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // The SDK contract says `get_root_tenant` MUST return a tenant with
        // `parent_id == None`. If no configured tenant has `parent_id == None`
        // we surface an Internal error instead of silently synthesizing one,
        // so tests that expect a root tenant fail loudly when the mock is
        // set up without one.
        self.tenants
            .values()
            .find(|(info, _)| info.parent_id.is_none())
            .map(|(info, _)| TenantInfo {
                parent_id: None,
                ..info.clone()
            })
            .ok_or_else(|| {
                TenantResolverError::Internal(
                    "MockTenantResolverClient: no configured tenant has parent_id = None"
                        .to_owned(),
                )
            })
    }

    async fn get_tenants(
        &self,
        ctx: &SecurityContext,
        ids: &[TenantId],
        _options: &GetTenantsOptions,
    ) -> Result<Vec<TenantInfo>, TenantResolverError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut result = Vec::new();
        for &id in ids {
            result.push(self.get_tenant(ctx, id).await?);
        }
        Ok(result)
    }

    async fn get_ancestors(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
        _options: &GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, TenantResolverError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some((info, ancestors)) = self.tenants.get(&id) {
            return Ok(GetAncestorsResponse {
                tenant: TenantRef::from(info.clone()),
                ancestors: ancestors.clone(),
            });
        }
        // Single-tenant fallback: root tenant with no ancestors.
        Ok(GetAncestorsResponse {
            tenant: TenantRef {
                id,
                status: TenantStatus::Active,
                tenant_type: None,
                parent_id: None,
                self_managed: false,
            },
            ancestors: vec![],
        })
    }

    async fn get_descendants(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
        options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsResponse, TenantResolverError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tenant_ref = if let Some((info, _)) = self.tenants.get(&id) {
            TenantRef::from(info.clone())
        } else {
            TenantRef {
                id,
                status: TenantStatus::Active,
                tenant_type: None,
                parent_id: None,
                self_managed: false,
            }
        };
        // The whole subtree, as the real resolver returns it (pre-order,
        // children unordered), down to `max_depth`.
        let mut descendants: Vec<TenantRef> = Vec::new();
        let mut stack: Vec<(TenantId, u32)> = vec![(id, 0)];
        while let Some((parent, depth)) = stack.pop() {
            if options.max_depth.is_some_and(|max| depth >= max) {
                continue;
            }
            for (info, _) in self.tenants.values() {
                if info.parent_id == Some(parent) {
                    descendants.push(TenantRef::from(info.clone()));
                    stack.push((info.id, depth + 1));
                }
            }
        }
        Ok(GetDescendantsResponse {
            tenant: tenant_ref,
            descendants,
        })
    }

    async fn is_ancestor(
        &self,
        _ctx: &SecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        _options: &IsAncestorOptions,
    ) -> Result<bool, TenantResolverError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if ancestor_id == descendant_id {
            return Ok(false);
        }
        if let Some((_, ancestors)) = self.tenants.get(&descendant_id) {
            return Ok(ancestors.iter().any(|a| a.id == ancestor_id));
        }
        Ok(false)
    }
}

/// Re-export plugin ID constants for test configurations.
pub use crate::domain::gts_helpers::{
    APIKEY_AUTH_PLUGIN_ID, OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID,
};

/// Builder for a fully-wired Control Plane test environment.
pub struct TestCpBuilder {
    credentials: Vec<(String, String)>,
    credstore: Option<Arc<dyn CredStoreClientV2>>,
    tenant_resolver: Option<MockTenantResolverClient>,
    circuit_breakers: Option<Arc<CircuitBreakers>>,
}

impl TestCpBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            credentials: Vec::new(),
            credstore: None,
            tenant_resolver: None,
            circuit_breakers: None,
        }
    }

    /// Drop the breakers of `circuit_breakers` on writes, as the gear does
    /// with the Data Plane's.
    #[must_use]
    pub(crate) fn with_circuit_breakers(mut self, circuit_breakers: Arc<CircuitBreakers>) -> Self {
        self.circuit_breakers = Some(circuit_breakers);
        self
    }

    /// Use `credstore` instead of a mock built from
    /// [`Self::with_credentials`] (e.g. a `MockCredStoreClient` the test
    /// keeps to seed secrets and read back the recorded `get`s).
    #[must_use]
    pub fn with_credstore(mut self, credstore: Arc<dyn CredStoreClientV2>) -> Self {
        self.credstore = Some(credstore);
        self
    }

    /// Pre-load credentials into the mock credstore client.
    #[must_use]
    pub fn with_credentials(mut self, creds: Vec<(String, String)>) -> Self {
        self.credentials = creds;
        self
    }

    /// Override the tenant resolver (for hierarchy tests).
    #[must_use]
    pub fn with_tenant_resolver(mut self, resolver: MockTenantResolverClient) -> Self {
        self.tenant_resolver = Some(resolver);
        self
    }

    /// Create repos, service, and mock credstore, register them in the
    /// provided `ClientHub`, and return the CP service trait object.
    pub(crate) fn build_and_register(
        self,
        hub: &ClientHub,
        rate_limiter: Arc<crate::domain::rate_limit::RateLimiter>,
    ) -> Arc<dyn ControlPlaneService> {
        let upstream_repo = Arc::new(InMemoryUpstreamRepo::new());
        let route_repo = Arc::new(InMemoryRouteRepo::new());
        let tenant_resolver: Arc<dyn TenantResolverClient> = Arc::new(
            self.tenant_resolver
                .unwrap_or_else(MockTenantResolverClient::single_tenant),
        );
        let credstore: Arc<dyn CredStoreClientV2> = self
            .credstore
            .unwrap_or_else(|| Arc::new(MockCredStoreClient::with_secrets(self.credentials)));
        hub.register::<dyn CredStoreClientV2>(credstore.clone());

        let mut cp = ControlPlaneServiceImpl::new(
            upstream_repo,
            route_repo,
            tenant_resolver,
            allow_all_enforcer(),
            credstore,
            Arc::new(SsrfGuard::disabled()),
            None,
        )
        .with_rate_limiter(rate_limiter)
        // The harness proxies to plaintext mocks, as its Data Plane allows.
        .with_allow_http_upstream(true);
        if let Some(circuit_breakers) = self.circuit_breakers {
            cp = cp.with_circuit_breakers(circuit_breakers);
        }
        Arc::new(cp)
    }
}

impl Default for TestCpBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for a fully-wired Data Plane test environment.
///
/// Requires that a `CredStoreClientV2` is already registered in the
/// `ClientHub` (e.g., via `TestCpBuilder`).
pub struct TestDpBuilder {
    request_timeout: Option<Duration>,
    authz_client: Option<Arc<dyn AuthZResolverApi>>,
    backend_selector: Option<Arc<dyn EndpointSelector>>,
    max_body_size: Option<usize>,
    skip_upstream_tls_verify: bool,
    token_http_config: Option<toolkit_http::HttpClientConfig>,
    token_cache_config: TokenCacheConfig,
    websocket_idle_timeout: Option<Duration>,
    websocket_close_timeout: Option<Duration>,
    websocket_rejection_body_limit: Option<usize>,
    metrics: Option<Arc<dyn crate::domain::ports::OagwMetricsPort>>,
    transform_plugins: Vec<(String, Arc<dyn crate::domain::plugin::TransformPlugin>)>,
    auth_plugins: Vec<(String, Arc<dyn crate::domain::plugin::AuthPlugin>)>,
    streaming_idle_timeout: Option<Duration>,
    circuit_breakers: Option<Arc<CircuitBreakers>>,
    upstream_ssrf_policy: bool,
}

impl TestDpBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            request_timeout: None,
            authz_client: None,
            backend_selector: None,
            max_body_size: None,
            skip_upstream_tls_verify: false,
            token_http_config: None,
            token_cache_config: TokenCacheConfig::default(),
            websocket_idle_timeout: None,
            websocket_close_timeout: None,
            websocket_rejection_body_limit: None,
            metrics: None,
            transform_plugins: Vec::new(),
            auth_plugins: Vec::new(),
            streaming_idle_timeout: None,
            circuit_breakers: None,
            upstream_ssrf_policy: false,
        }
    }

    /// Override the request timeout (useful for timeout tests).
    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// Register a transform plugin next to the built-ins.
    #[must_use]
    pub(crate) fn with_transform_plugin(
        mut self,
        plugin_id: &str,
        plugin: Arc<dyn crate::domain::plugin::TransformPlugin>,
    ) -> Self {
        self.transform_plugins.push((plugin_id.to_owned(), plugin));
        self
    }

    /// Register an auth plugin under `plugin_id`, replacing a built-in of
    /// that id.
    #[must_use]
    pub(crate) fn with_auth_plugin(
        mut self,
        plugin_id: &str,
        plugin: Arc<dyn crate::domain::plugin::AuthPlugin>,
    ) -> Self {
        self.auth_plugins.push((plugin_id.to_owned(), plugin));
        self
    }

    /// Record the Data Plane's metrics in `metrics` instead of dropping them.
    #[must_use]
    pub(crate) fn with_metrics(
        mut self,
        metrics: Arc<dyn crate::domain::ports::OagwMetricsPort>,
    ) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Override the AuthZ client (useful for authorization tests).
    #[must_use]
    pub fn with_authz_client(mut self, client: Arc<dyn AuthZResolverApi>) -> Self {
        self.authz_client = Some(client);
        self
    }

    /// Override the maximum request body size (useful for body-limit tests).
    #[must_use]
    pub fn with_max_body_size(mut self, size: usize) -> Self {
        self.max_body_size = Some(size);
        self
    }

    /// Skip upstream TLS certificate verification. **Test use only.**
    #[must_use]
    pub fn with_skip_upstream_tls_verify(mut self, allow: bool) -> Self {
        self.skip_upstream_tls_verify = allow;
        self
    }

    /// Inject a shared `EndpointSelector` so callers can hold the same
    /// instance that the DP service uses (e.g. for `invalidate()` calls).
    #[must_use]
    pub(crate) fn with_backend_selector(mut self, selector: Arc<dyn EndpointSelector>) -> Self {
        self.backend_selector = Some(selector);
        self
    }

    /// Override the HTTP client config for OAuth2 token endpoints.
    /// Pass `HttpClientConfig::for_testing()` to allow plain HTTP in tests.
    #[must_use]
    pub fn with_token_http_config(mut self, config: toolkit_http::HttpClientConfig) -> Self {
        self.token_http_config = Some(config);
        self
    }

    /// Override the token cache configuration.
    #[must_use]
    pub fn with_token_cache_config(mut self, config: TokenCacheConfig) -> Self {
        self.token_cache_config = config;
        self
    }

    /// Override the WebSocket idle timeout (useful for idle-timeout tests).
    #[must_use]
    pub fn with_websocket_idle_timeout(mut self, timeout: Duration) -> Self {
        self.websocket_idle_timeout = Some(timeout);
        self
    }

    /// Override the WebSocket Close frame handshake timeout.
    #[must_use]
    pub fn with_websocket_close_timeout(mut self, timeout: Duration) -> Self {
        self.websocket_close_timeout = Some(timeout);
        self
    }

    /// Override the SSE streaming idle timeout.
    #[must_use]
    pub fn with_streaming_idle_timeout(mut self, timeout: Duration) -> Self {
        self.streaming_idle_timeout = Some(timeout);
        self
    }

    /// Override the relayed body limit of a refused WebSocket upgrade.
    #[must_use]
    pub fn with_websocket_rejection_body_limit(mut self, bytes: usize) -> Self {
        self.websocket_rejection_body_limit = Some(bytes);
        self
    }

    /// Resolve upstream hosts in the engine under the default SSRF policy.
    #[must_use]
    pub fn with_upstream_ssrf_policy(mut self) -> Self {
        self.upstream_ssrf_policy = true;
        self
    }

    /// Use `circuit_breakers`, shared with the Control Plane, as the gear
    /// does.
    #[must_use]
    pub(crate) fn with_circuit_breakers(mut self, circuit_breakers: Arc<CircuitBreakers>) -> Self {
        self.circuit_breakers = Some(circuit_breakers);
        self
    }

    /// Fetch `CredStoreClientV2` from the hub, create a DP service with
    /// the given CP, and return the trait object.
    pub(crate) fn build_and_register(
        self,
        hub: &ClientHub,
        cp: Arc<dyn ControlPlaneService>,
        rate_limiter: Arc<crate::domain::rate_limit::RateLimiter>,
    ) -> Arc<dyn DataPlaneService> {
        self.build_and_register_with_streams(hub, cp, rate_limiter)
            .0
    }

    /// [`Self::build_and_register`], plus the handle the gear stops the
    /// service's SSE streams and WebSocket relays with.
    pub(crate) fn build_and_register_with_streams(
        self,
        hub: &ClientHub,
        cp: Arc<dyn ControlPlaneService>,
        rate_limiter: Arc<crate::domain::rate_limit::RateLimiter>,
    ) -> (Arc<dyn DataPlaneService>, StreamShutdown) {
        let credstore = hub
            .get::<dyn CredStoreClientV2>()
            .expect("CredStoreClientV2 must be registered before building DP");

        let authz_client = self
            .authz_client
            .unwrap_or_else(|| Arc::new(MockAuthZResolverClient));
        let policy_enforcer = PolicyEnforcer::new(authz_client);

        ensure_crypto_provider();
        let engine = Arc::new(
            crate::infra::proxy::engine::ProxyEngine::new(
                &crate::infra::proxy::engine::EngineSettings {
                    connect_timeout: Duration::from_secs(10),
                    read_timeout: Duration::from_secs(30),
                    protocol_cache_ttl: Duration::from_secs(3600),
                    #[cfg(feature = "test-utils")]
                    skip_upstream_tls_verify: self.skip_upstream_tls_verify,
                },
                Arc::new(if self.upstream_ssrf_policy {
                    SsrfGuard::from_config(&Default::default()).expect("default SSRF policy")
                } else {
                    SsrfGuard::disabled()
                }),
            )
            .expect("test proxy engine"),
        );

        let backend_selector: Arc<dyn EndpointSelector> =
            self.backend_selector.unwrap_or_else(|| {
                Arc::new(
                    crate::infra::proxy::endpoint_selector::PoolEndpointSelector::new(Arc::new(
                        SsrfGuard::disabled(),
                    )),
                )
            });

        let mut svc = DataPlaneServiceImpl::new(
            cp,
            credstore,
            policy_enforcer,
            self.token_http_config,
            self.token_cache_config,
            backend_selector,
            engine,
            self.metrics
                .unwrap_or_else(|| Arc::new(crate::domain::ports::NoopMetrics)),
            rate_limiter,
            self.circuit_breakers
                .unwrap_or_else(|| Arc::new(CircuitBreakers::new())),
        )
        .with_allow_http_upstream(true);
        if let Some(timeout) = self.request_timeout {
            svc = svc.with_request_timeout(timeout);
        }
        if let Some(size) = self.max_body_size {
            svc = svc.with_max_body_size(size);
        }
        if let Some(timeout) = self.websocket_idle_timeout {
            svc = svc.with_websocket_idle_timeout(timeout);
        }
        if let Some(timeout) = self.websocket_close_timeout {
            svc = svc.with_websocket_close_timeout(timeout);
        }
        if let Some(bytes) = self.websocket_rejection_body_limit {
            svc = svc.with_websocket_rejection_body_limit(bytes);
        }
        for (plugin_id, plugin) in self.transform_plugins {
            svc = svc.with_transform_plugin(&plugin_id, plugin);
        }
        for (plugin_id, plugin) in self.auth_plugins {
            svc = svc.with_auth_plugin(&plugin_id, plugin);
        }
        if let Some(timeout) = self.streaming_idle_timeout {
            svc = svc.with_streaming_idle_timeout(timeout);
        }
        let streams = svc.stream_shutdown();
        (Arc::new(svc), streams)
    }
}

impl Default for TestDpBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Test harness providing both an `AppState` (for REST handlers) and a
/// `ServiceGatewayClientV1` facade (for programmatic data setup in tests).
pub struct TestAppState {
    pub state: crate::gear::AppState,
    pub facade: Arc<dyn ServiceGatewayClientV1>,
    /// What the gear's `stop` ends the Data Plane's open streams with.
    pub(crate) stream_shutdown: StreamShutdown,
}

/// Build an `AppState` and facade for integration tests.
///
/// Use `result.state` when constructing an axum test router and
/// `result.facade` when you need to create data programmatically
/// (e.g. `facade.create_upstream(…)`).
pub fn build_test_app_state(
    hub: &ClientHub,
    cp_builder: TestCpBuilder,
    dp_builder: TestDpBuilder,
) -> TestAppState {
    let backend_selector: Arc<dyn EndpointSelector> = Arc::new(
        crate::infra::proxy::endpoint_selector::PoolEndpointSelector::new(Arc::new(
            SsrfGuard::disabled(),
        )),
    );
    // The gear hands one `max_body_size_bytes` to both the handler and the
    // Data Plane, so a limit set for the Data Plane applies to the handler too.
    let max_body_size_bytes = dp_builder.max_body_size.unwrap_or(100 * 1024 * 1024);
    // One limiter and one breaker registry, as the gear wires them: Control
    // Plane writes drop what the Data Plane enforces.
    let rate_limiter = Arc::new(crate::domain::rate_limit::RateLimiter::new());
    let circuit_breakers = Arc::new(CircuitBreakers::new());
    let cp = cp_builder
        .with_circuit_breakers(circuit_breakers.clone())
        .build_and_register(hub, rate_limiter.clone());
    let (dp, stream_shutdown) = dp_builder
        .with_backend_selector(backend_selector.clone())
        .with_circuit_breakers(circuit_breakers)
        .build_and_register_with_streams(hub, cp.clone(), rate_limiter);
    let facade: Arc<dyn ServiceGatewayClientV1> = Arc::new(ServiceGatewayClientV1Facade::new(
        cp.clone(),
        dp.clone(),
        backend_selector.clone(),
    ));
    hub.register::<dyn ServiceGatewayClientV1>(facade.clone());
    TestAppState {
        state: crate::gear::AppState {
            cp,
            dp,
            backend_selector,
            config: crate::config::RuntimeConfig {
                max_body_size_bytes,
                websocket_idle_timeout_secs: 300,
                websocket_close_timeout_secs: 5,
                streaming_idle_timeout_secs: 300,
                management_api_enabled: true,
            },
            stream_shutdown: stream_shutdown.clone(),
        },
        facade,
        stream_shutdown,
    }
}

/// Build a fully wired `ServiceGatewayClientV1` facade for integration tests.
/// Returns the facade registered in `client_hub`.
pub fn build_test_gateway(
    hub: &ClientHub,
    cp_builder: TestCpBuilder,
    dp_builder: TestDpBuilder,
) -> Arc<dyn ServiceGatewayClientV1> {
    let backend_selector: Arc<dyn EndpointSelector> =
        dp_builder.backend_selector.clone().unwrap_or_else(|| {
            Arc::new(
                crate::infra::proxy::endpoint_selector::PoolEndpointSelector::new(Arc::new(
                    SsrfGuard::disabled(),
                )),
            )
        });
    // One limiter and one breaker registry, as the gear wires them: Control
    // Plane writes drop what the Data Plane enforces.
    let rate_limiter = Arc::new(crate::domain::rate_limit::RateLimiter::new());
    let circuit_breakers = Arc::new(CircuitBreakers::new());
    let cp = cp_builder
        .with_circuit_breakers(circuit_breakers.clone())
        .build_and_register(hub, rate_limiter.clone());
    let dp = dp_builder
        .with_backend_selector(backend_selector.clone())
        .with_circuit_breakers(circuit_breakers)
        .build_and_register(hub, cp.clone(), rate_limiter);
    let oagw: Arc<dyn ServiceGatewayClientV1> =
        Arc::new(ServiceGatewayClientV1Facade::new(cp, dp, backend_selector));
    hub.register::<dyn ServiceGatewayClientV1>(oagw.clone());
    oagw
}

#[cfg(test)]
pub use unavailable::UnavailableStorage;

#[cfg(test)]
mod unavailable {
    use std::collections::HashSet;

    use async_trait::async_trait;
    use uuid::Uuid;

    use crate::domain::model::{ListQuery, Route, Upstream};
    use crate::domain::repo::{
        DeleteOutcome, RegistryRowRepository, RepositoryError, RouteRepository, RowKey, Tags,
        UpstreamRepository,
    };

    /// Repositories whose every call fails, as a database outage would.
    pub struct UnavailableStorage;

    fn unavailable() -> RepositoryError {
        RepositoryError::Internal("storage unavailable".into())
    }

    #[async_trait]
    impl UpstreamRepository for UnavailableStorage {
        async fn create(&self, _: Upstream) -> Result<Upstream, RepositoryError> {
            Err(unavailable())
        }
        async fn get_by_id(&self, _: Uuid, _: Uuid) -> Result<Upstream, RepositoryError> {
            Err(unavailable())
        }
        async fn list(&self, _: Uuid, _: &ListQuery) -> Result<Vec<Upstream>, RepositoryError> {
            Err(unavailable())
        }
        async fn update(
            &self,
            _: Upstream,
            _: Option<oagw_sdk::Revision>,
        ) -> Result<Upstream, RepositoryError> {
            Err(unavailable())
        }
        async fn delete(
            &self,
            _: Uuid,
            _: Uuid,
            _: Option<oagw_sdk::Revision>,
        ) -> Result<(), RepositoryError> {
            Err(unavailable())
        }
        async fn list_by_alias_for_tenants(
            &self,
            _: &str,
            _: &HashSet<Uuid>,
            _: Tags,
        ) -> Result<Vec<Upstream>, RepositoryError> {
            Err(unavailable())
        }
    }

    #[async_trait]
    impl RegistryRowRepository for UnavailableStorage {
        async fn list_upstreams(&self) -> Result<Vec<Upstream>, RepositoryError> {
            Err(unavailable())
        }
        async fn list_routes(&self) -> Result<Vec<Route>, RepositoryError> {
            Err(unavailable())
        }
        async fn delete_upstream_if_unused(
            &self,
            _: Uuid,
            _: Uuid,
        ) -> Result<DeleteOutcome, RepositoryError> {
            Err(unavailable())
        }
    }

    #[async_trait]
    impl RouteRepository for UnavailableStorage {
        async fn create(&self, _: Route) -> Result<Route, RepositoryError> {
            Err(unavailable())
        }
        async fn get_by_id(&self, _: Uuid, _: Uuid) -> Result<Route, RepositoryError> {
            Err(unavailable())
        }
        async fn list(
            &self,
            _: Uuid,
            _: Option<Uuid>,
            _: &ListQuery,
        ) -> Result<Vec<Route>, RepositoryError> {
            Err(unavailable())
        }
        async fn find_matching_in_tenants(
            &self,
            _: &[Uuid],
            _: &[Uuid],
            _: &str,
            _: &str,
            _: Tags,
        ) -> Result<Route, RepositoryError> {
            Err(unavailable())
        }
        async fn list_proxy_routes(
            &self,
            _: &[RowKey],
        ) -> Result<Vec<(RowKey, Vec<Route>)>, RepositoryError> {
            Err(unavailable())
        }
        async fn update(
            &self,
            _: Route,
            _: Option<oagw_sdk::Revision>,
        ) -> Result<Route, RepositoryError> {
            Err(unavailable())
        }
        async fn delete(
            &self,
            _: Uuid,
            _: Uuid,
            _: Option<oagw_sdk::Revision>,
        ) -> Result<(), RepositoryError> {
            Err(unavailable())
        }
        async fn delete_by_upstream(&self, _: Uuid, _: Uuid) -> Result<(), RepositoryError> {
            Err(unavailable())
        }
    }
}

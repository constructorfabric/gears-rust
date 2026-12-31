//! The worker's sign-in as the integration tests run it: the test identity
//! provider over TLS and the shipped OIDC plugin that validates its tokens.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverApi, AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
    ClientCredentialsOutcome, ClientCredentialsRequest,
};
use event_broker_expense_reports_test_idp::{Persona, TestIdp};
use oidc_authn_plugin::authenticate::OidcAuthNPlugin;
use oidc_authn_plugin::config::OidcAuthNGearConfig;
use oidc_authn_plugin::domain::metrics::AuthNMetrics;
use oidc_authn_plugin::infra::idp_http::IdpHttpClient;
use oidc_authn_plugin::infra::runtime::build_oidc_authn_plugin;
use reports::worker::WorkerSignIn;
use reports::{Config, ConfigFile, WorkerTenant};
use serde_json::json;
use tempfile::TempDir;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::{Uuid, uuid};

/// Upper bound for every awaited step: a sign-in is a few loopback TLS round
/// trips, and a refused port costs the token client's retries (under 1 s).
pub const BOUND: Duration = Duration::from_secs(10);

pub const REALM: &str = "expense-reports";
pub const AUDIENCE: &str = "expense-reports";
pub const WORKER: &str = "gts.fabrikam.finance.reports.worker.v1~";
pub const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
pub const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");
pub const CLIENT_A: &str = "reports-worker-a";
pub const CLIENT_B: &str = "reports-worker-b";

pub async fn within<F: Future>(step: F) -> F::Output {
    match tokio::time::timeout(BOUND, step).await {
        Ok(output) => output,
        Err(elapsed) => panic!("step did not finish within {BOUND:?}: {elapsed}"),
    }
}

pub fn worker_a_secret() -> &'static str {
    let Some(secret) = Persona::WorkerA.client_secret() else {
        panic!("WorkerA has a client secret");
    };
    secret
}

pub fn worker_tenant(tenant_id: Uuid, client_id: &str, client_secret: &str) -> WorkerTenant {
    serde_json::from_value(json!({
        "tenant_id": tenant_id,
        "client_id": client_id,
        "client_secret": client_secret,
    }))
    .unwrap_or_else(|error| panic!("the worker tenant entry should deserialize: {error}"))
}

/// Stands in for authn-resolver's plugin selection: forwards every call to
/// the one shipped OIDC plugin and does nothing else. The process tests run
/// the real selection.
struct OnePlugin(OidcAuthNPlugin);

#[async_trait]
impl AuthNResolverApi for OnePlugin {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        AuthNResolverPluginBackend::authenticate(&self.0, ctx, req).await
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        AuthNResolverPluginBackend::exchange_client_credentials(&self.0, ctx, req).await
    }
}

/// A test identity provider and its CA bundle in a directory the test owns
/// and removes.
pub struct SignInFixture {
    pub idp: TestIdp,
    _dir: TempDir,
    pub ca_bundle: PathBuf,
}

impl SignInFixture {
    pub async fn spawn() -> Self {
        let idp = within(TestIdp::spawn(REALM)).await;
        let dir = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("a temp dir should be created: {error}"));
        let ca_bundle = idp.write_ca_bundle(dir.path());
        Self {
            idp,
            _dir: dir,
            ca_bundle,
        }
    }

    /// The plugin as `OidcAuthNPluginGear::init` builds it (strict URL
    /// policy, the CA bundle from config), expecting `audience`.
    fn plugin(&self, audience: &str) -> OidcAuthNPlugin {
        let config: OidcAuthNGearConfig = serde_json::from_value(json!({
            "vendor": "expense-reports",
            "jwt": {
                "clock_skew_leeway": "60s",
                "require_audience": true,
                "expected_audience": [audience],
                "trusted_issuers": [{ "issuer": self.idp.issuer() }],
                "claim_mapping": {
                    "subject_id": "sub",
                    "subject_tenant_id": "tenant_id",
                    "subject_type": "sub_type",
                    "token_scopes": "scope"
                }
            },
            "http_client": {
                "request_timeout": "5s",
                "custom_ca_certificate_paths": [self.ca_bundle.to_string_lossy()]
            },
            "s2s_oauth": {
                "discovery_url": self.idp.issuer(),
                "default_subject_type": WORKER
            }
        }))
        .unwrap_or_else(|error| panic!("the plugin config block should deserialize: {error}"));
        let resolved = config.resolve().unwrap_or_else(|error| {
            panic!("the plugin config should resolve in strict mode: {error}")
        });
        let http_client = IdpHttpClient::from_settings(
            resolved.request_timeout,
            resolved.custom_ca_certificate_paths.as_slice(),
        )
        .unwrap_or_else(|error| panic!("the IdP HTTP client should build: {error}"));
        let metrics = Arc::new(AuthNMetrics::new(&opentelemetry::global::meter(
            "reports.worker-sign-in-test",
        )));
        build_oidc_authn_plugin(
            resolved.jwt_validation,
            resolved.issuer_trust,
            resolved.plugin,
            http_client,
            metrics,
        )
        .unwrap_or_else(|error| panic!("the plugin should build: {error}"))
    }

    /// The worker role's validated configuration, with its token issuer at
    /// `issuer` and this provider's CA bundle.
    fn worker_config(&self, issuer: &str) -> Config {
        let file: ConfigFile = serde_json::from_value(json!({
            "role": "worker",
            "broker_url": "http://broker.example.test:8080",
            "sign_in": {
                "url": "https://localhost:8443",
                "realm": "expense-reports",
                "client_id": "reports-web",
            },
            "worker_tenants": [{
                "tenant_id": TENANT_A,
                "client_id": CLIENT_A,
                "client_secret": worker_a_secret(),
            }],
            "worker_token_issuer": {
                "url": issuer,
                "ca_certificate_paths": [self.ca_bundle],
            },
            "page_dir": "/app/ui",
        }))
        .unwrap_or_else(|error| panic!("the worker config should deserialize: {error}"));
        Config::try_from(file)
            .unwrap_or_else(|error| panic!("the worker config should be valid: {error}"))
    }

    /// The worker's sign-in against `issuer`, with the plugin expecting
    /// `audience`.
    pub fn sign_in_at(&self, issuer: &str, audience: &str) -> WorkerSignIn {
        let config = self.worker_config(issuer);
        WorkerSignIn::new(
            config.worker_token_issuer(),
            config.broker_url(),
            Arc::new(OnePlugin(self.plugin(audience))),
        )
        .unwrap_or_else(|error| panic!("the issuer's CA bundle should load: {error}"))
    }

    /// The worker's sign-in against this provider, as the example configures it.
    pub fn sign_in(&self) -> WorkerSignIn {
        self.sign_in_at(&self.idp.issuer(), AUDIENCE)
    }
}

//! A worker signs each tenant's client in at the test identity provider, over
//! TLS with the CA from its configuration, and the shipped OIDC plugin
//! validates the first token.

use std::future::Future;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverApi, AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
    ClientCredentialsOutcome, ClientCredentialsRequest,
};
use event_broker_expense_reports_test_idp::{Persona, TestIdp};
use event_broker_sdk::rest::RestTls;
use oidc_authn_plugin::authenticate::OidcAuthNPlugin;
use oidc_authn_plugin::config::OidcAuthNGearConfig;
use oidc_authn_plugin::domain::metrics::AuthNMetrics;
use oidc_authn_plugin::infra::idp_http::IdpHttpClient;
use oidc_authn_plugin::infra::runtime::build_oidc_authn_plugin;
use reports::worker::{SignInFailure, WorkerIdentityError, WorkerSignIn, WorkerSignInSetupError};
use reports::{Config, ConfigFile, WorkerTenant};
use serde_json::json;
use tempfile::TempDir;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use toolkit_security::tls::{TlsBundle, TlsBundleSpec};
use uuid::{Uuid, uuid};

/// Upper bound for every awaited step: a sign-in is a few loopback TLS round
/// trips, and a refused port costs the token client's retries (under 1 s).
const BOUND: Duration = Duration::from_secs(10);

const REALM: &str = "expense-reports";
const AUDIENCE: &str = "expense-reports";
const WORKER: &str = "gts.fabrikam.finance.reports.worker.v1~";
const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");
const CLIENT_A: &str = "reports-worker-a";
const CLIENT_B: &str = "reports-worker-b";

async fn within<F: Future>(step: F) -> F::Output {
    match tokio::time::timeout(BOUND, step).await {
        Ok(output) => output,
        Err(elapsed) => panic!("step did not finish within {BOUND:?}: {elapsed}"),
    }
}

fn worker_a_secret() -> &'static str {
    let Some(secret) = Persona::WorkerA.client_secret() else {
        panic!("WorkerA has a client secret");
    };
    secret
}

fn worker_tenant(tenant_id: Uuid, client_id: &str, client_secret: &str) -> WorkerTenant {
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
struct SignInFixture {
    idp: TestIdp,
    _dir: TempDir,
    ca_bundle: PathBuf,
}

impl SignInFixture {
    async fn spawn() -> Self {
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
    fn sign_in_at(&self, issuer: &str, audience: &str) -> WorkerSignIn {
        let config = self.worker_config(issuer);
        WorkerSignIn::new(
            config.worker_token_issuer(),
            config.broker_url(),
            Arc::new(OnePlugin(self.plugin(audience))),
        )
        .unwrap_or_else(|error| panic!("the issuer's CA bundle should load: {error}"))
    }

    /// The worker's sign-in against this provider, as the example configures it.
    fn sign_in(&self) -> WorkerSignIn {
        self.sign_in_at(&self.idp.issuer(), AUDIENCE)
    }
}

#[tokio::test]
async fn a_worker_signs_in_as_its_tenants_service_client() {
    let fixture = SignInFixture::spawn().await;
    let sign_in = fixture.sign_in();

    let identity = within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, worker_a_secret())))
        .await
        .expect("worker-a should sign in");
    within(identity.shutdown()).await;

    // The expiry is the issued token's; only its presence is checked here.
    assert!(
        identity.context.expires_at().is_some(),
        "{:?}",
        identity.context
    );
    let mut context =
        serde_json::to_value(&identity.context).expect("the context should serialize");
    if let Some(fields) = context.as_object_mut() {
        fields.remove("expires_at");
    }
    assert_eq!(
        (identity.tenant_id, context),
        (
            TENANT_A,
            json!({
                "subject_id": "22000000-0000-4000-8000-000000000001",
                "subject_type": WORKER,
                "subject_tenant_id": "a0000000-0000-4000-8000-000000000001",
                "token_scopes": [],
            }),
        )
    );
    assert_eq!(
        (
            fixture.idp.client_credentials_requests(CLIENT_A),
            fixture.idp.client_credentials_requests(CLIENT_B),
        ),
        (1, 0)
    );
}

#[tokio::test]
async fn a_refused_or_wrong_client_secret_fails_with_kind_refused() {
    let fixture = SignInFixture::spawn().await;
    let sign_in = fixture.sign_in();
    let planted_secret = "planted-wrong-secret-for-worker-a";

    let wrong_secret = within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, planted_secret)))
        .await
        .err();
    fixture.idp.refuse_client(CLIENT_A);
    let refused_client =
        within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, worker_a_secret())))
            .await
            .err();

    let refused = WorkerIdentityError {
        tenant_id: TENANT_A,
        client_id: CLIENT_A.to_owned(),
        kind: SignInFailure::Refused { status: 401 },
    };
    assert_eq!(
        (wrong_secret.clone(), refused_client.clone()),
        (Some(refused.clone()), Some(refused))
    );
    let rendered = [wrong_secret, refused_client]
        .into_iter()
        .flatten()
        .flat_map(|error| [error.to_string(), format!("{error:?}")])
        .collect::<Vec<_>>();
    assert_eq!(
        rendered
            .iter()
            .filter(|text| text.contains(planted_secret) || text.contains(worker_a_secret()))
            .collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 2);
}

#[tokio::test]
async fn an_unreachable_identity_provider_fails_with_kind_unreachable() {
    let fixture = SignInFixture::spawn().await;
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port should bind");
        listener
            .local_addr()
            .expect("a bound listener has an address")
            .port()
    };
    let sign_in = fixture.sign_in_at(
        &format!("https://127.0.0.1:{port}/realms/{REALM}"),
        AUDIENCE,
    );

    let error = within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, worker_a_secret())))
        .await
        .err();

    assert_eq!(
        error,
        Some(WorkerIdentityError {
            tenant_id: TENANT_A,
            client_id: CLIENT_A.to_owned(),
            kind: SignInFailure::Unreachable,
        })
    );
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 0);
}

#[tokio::test]
async fn a_token_the_authn_resolver_refuses_fails_with_kind_not_accepted() {
    let fixture = SignInFixture::spawn().await;
    let sign_in = fixture.sign_in_at(&fixture.idp.issuer(), "another-audience");

    let error = within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, worker_a_secret())))
        .await
        .err();

    assert_eq!(
        error,
        Some(WorkerIdentityError {
            tenant_id: TENANT_A,
            client_id: CLIENT_A.to_owned(),
            kind: SignInFailure::NotAccepted,
        })
    );
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 1);
}

/// A TLS policy that refuses the configured plaintext `broker_url` stops start-up
/// before any tenant signs in; the standalone default keeps accepting it.
#[tokio::test]
async fn a_tls_policy_that_refuses_the_broker_url_stops_start_up() {
    let fixture = SignInFixture::spawn().await;
    let trust = TlsBundle::load(
        "broker",
        TlsBundleSpec::new(None, None, Some(fixture.ca_bundle.clone())),
    )
    .unwrap_or_else(|error| panic!("the CA bundle should load as a TLS bundle: {error}"));

    let refused = fixture.sign_in().with_broker_tls(RestTls::bundle(trust));
    let Err(WorkerSignInSetupError::BrokerRefused { source }) = refused else {
        panic!("an https-only policy must refuse http://broker.example.test:8080");
    };
    let reason = source.to_string();
    assert!(reason.contains("over https"), "{reason}");
    assert!(!reason.contains("broker.example.test"), "{reason}");

    let standalone = fixture.sign_in().with_broker_tls(RestTls::default());
    assert!(standalone.is_ok(), "{:?}", standalone.err());
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 0);
}

#[tokio::test]
async fn a_token_of_another_tenant_fails_with_kind_not_accepted() {
    let fixture = SignInFixture::spawn().await;
    let sign_in = fixture.sign_in();

    let error = within(sign_in.sign_in(&worker_tenant(TENANT_B, CLIENT_A, worker_a_secret())))
        .await
        .err();

    assert_eq!(
        error,
        Some(WorkerIdentityError {
            tenant_id: TENANT_B,
            client_id: CLIENT_A.to_owned(),
            kind: SignInFailure::NotAccepted,
        })
    );
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 1);
}

//! The test `IdP` against the shipped OIDC plugin, wired as its gear wires it
//! (strict URL policy, the CA bundle from config), and against the platform
//! token provider the workers use.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
};
use base64::Engine as _;
use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use oidc_authn_plugin::authenticate::OidcAuthNPlugin;
use oidc_authn_plugin::config::OidcAuthNGearConfig;
use oidc_authn_plugin::domain::metrics::AuthNMetrics;
use oidc_authn_plugin::infra::idp_http::IdpHttpClient;
use oidc_authn_plugin::infra::runtime::build_oidc_authn_plugin;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use secrecy::ExposeSecret;
use serde_json::json;
use toolkit_auth::{
    ClientCredentials, HttpOperation, OAuthClientConfig, SecretString, TokenEndpoint, TokenError,
    TokenProvider,
};
use toolkit_gts::gts_id;
use toolkit_http::{HttpClientBuilder, HttpClientConfig};
use toolkit_security::{PlatformSecurityContext, SecurityContext};

/// Upper bound for every awaited step: a loopback TLS round trip takes milliseconds.
const BOUND: Duration = Duration::from_secs(10);

/// How long a stalled client's token request is watched for an answer: a
/// loopback answer takes milliseconds, and the token endpoint preset's 30 s
/// request timeout (`libs/toolkit-http/src/config.rs:947`) runs out before
/// any retry, so the stalled request is sent once.
const STALL_WINDOW: Duration = Duration::from_secs(2);

const REALM: &str = "expense-reports";
const EMPLOYEE: &str = gts_id!("gts.fabrikam.finance.reports.employee.v1~");
const WORKER: &str = gts_id!("gts.fabrikam.finance.reports.worker.v1~");

async fn within<F: Future>(step: F) -> F::Output {
    match tokio::time::timeout(BOUND, step).await {
        Ok(output) => output,
        Err(elapsed) => panic!("step did not finish within {BOUND:?}: {elapsed}"),
    }
}

/// The plugin as `OidcAuthNPluginGear::init` builds it: the gear config
/// block, `resolve()` (strict), `IdpHttpClient::from_settings` and
/// `build_oidc_authn_plugin`.
fn production_plugin(idp: &TestIdp, ca_bundle: &Path) -> OidcAuthNPlugin {
    let config: OidcAuthNGearConfig = match serde_json::from_value(json!({
        "vendor": "expense-reports",
        "jwt": {
            "clock_skew_leeway": "60s",
            "require_audience": true,
            "expected_audience": ["expense-reports"],
            "trusted_issuers": [{ "issuer": idp.issuer() }],
            "claim_mapping": {
                "subject_id": "sub",
                "subject_tenant_id": "tenant_id",
                "subject_type": "sub_type",
                "token_scopes": "scope"
            }
        },
        "http_client": {
            "request_timeout": "5s",
            "custom_ca_certificate_paths": [ca_bundle.to_string_lossy()]
        },
        "s2s_oauth": {
            "discovery_url": idp.issuer(),
            "default_subject_type": WORKER
        }
    })) {
        Ok(config) => config,
        Err(error) => panic!("the plugin config block should deserialize: {error}"),
    };
    let resolved = match config.resolve() {
        Ok(resolved) => resolved,
        Err(error) => panic!("the plugin config should resolve in strict mode: {error:#}"),
    };
    let http_client = match IdpHttpClient::from_settings(
        resolved.request_timeout,
        resolved.custom_ca_certificate_paths.as_slice(),
    ) {
        Ok(client) => client,
        Err(error) => panic!("the IdP HTTP client should build: {error}"),
    };
    let metrics = Arc::new(AuthNMetrics::new(&opentelemetry::global::meter(
        "test-idp.integration-test",
    )));
    match build_oidc_authn_plugin(
        resolved.jwt_validation,
        resolved.issuer_trust,
        resolved.plugin,
        http_client,
        metrics,
    ) {
        Ok(plugin) => plugin,
        Err(error) => panic!("the plugin should build: {error}"),
    }
}

/// A worker's token provider: the token endpoint from the issuer's discovery
/// document, HTTP Basic client authentication, the CA in the trust store.
fn worker_provider(
    idp: &TestIdp,
    ca_bundle: &Path,
    client_id: &str,
    secret: &str,
) -> TokenProvider {
    let mut http = HttpClientConfig::token_endpoint();
    http.extra_root_certs = ca_certificates(ca_bundle);
    let issuer = match idp.issuer().parse() {
        Ok(issuer) => issuer,
        Err(error) => panic!("the issuer should be a URL: {error}"),
    };
    let config = OAuthClientConfig {
        jitter_max: Duration::ZERO,
        http_config: Some(http),
        ..OAuthClientConfig::new(
            TokenEndpoint::Issuer(issuer),
            client_id,
            ClientCredentials::SecretBasic(SecretString::new(secret)),
        )
    };
    match TokenProvider::new(config) {
        Ok(provider) => provider,
        Err(error) => panic!("the token provider should build: {error}"),
    }
}

fn ca_certificates(ca_bundle: &Path) -> Arc<[CertificateDer<'static>]> {
    let certificates = match CertificateDer::pem_file_iter(ca_bundle) {
        Ok(certificates) => certificates.collect::<Result<Vec<_>, _>>(),
        Err(error) => panic!("the CA bundle should open: {error}"),
    };
    match certificates {
        Ok(certificates) => certificates.into(),
        Err(error) => panic!("the CA bundle should parse: {error}"),
    }
}

/// An `IdP` and its CA bundle in a directory the test owns and removes.
async fn idp_with_bundle() -> (TestIdp, tempfile::TempDir, PathBuf) {
    let idp = within(TestIdp::spawn(REALM)).await;
    let dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(error) => panic!("a temp dir should be created: {error}"),
    };
    let ca_bundle = idp.write_ca_bundle(dir.path());
    (idp, dir, ca_bundle)
}

/// The plugin's answer for `token`, through the backend contract the
/// resolver calls.
async fn authenticate(plugin: &OidcAuthNPlugin, token: &str) -> AuthenticationOutcome {
    within(AuthNResolverPluginBackend::authenticate(
        plugin,
        PlatformSecurityContext::outbound_marker(),
        AuthenticationRequest::new(token),
    ))
    .await
    .unwrap_or_else(|error| panic!("the plugin should answer: {error}"))
}

/// The context an accepted `token` yields, carrying `token` as its bearer.
fn accepted(outcome: AuthenticationOutcome, token: &str) -> SecurityContext {
    let AuthenticationOutcome::Authenticated(result) = outcome else {
        panic!("the token should be accepted: {outcome:?}");
    };
    result
        .security_context(&secrecy::SecretString::from(token.to_owned()))
        .unwrap_or_else(|error| panic!("the identity should be usable: {error}"))
}

/// `context` as JSON without its `expires_at`, after checking that it is the
/// token's `exp`.
fn identity_json(context: &SecurityContext, token: &str) -> serde_json::Value {
    let Some(expires_at) = context.expires_at() else {
        panic!("the context should carry its token's expiry");
    };
    assert_eq!(
        Some(expires_at.unix_timestamp()),
        token_payload(token)["exp"].as_i64(),
        "the context expires with its token"
    );
    let mut serialized = serde_json::to_value(context)
        .unwrap_or_else(|error| panic!("the context should serialize: {error}"));
    if let Some(fields) = serialized.as_object_mut() {
        fields.remove("expires_at");
    }
    serialized
}

fn token_payload(token: &str) -> serde_json::Value {
    let Some(payload) = token.split('.').nth(1) else {
        panic!("a JWT has a payload segment");
    };
    let bytes = match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) {
        Ok(bytes) => bytes,
        Err(error) => panic!("the payload should be base64url: {error}"),
    };
    match serde_json::from_slice(&bytes) {
        Ok(claims) => claims,
        Err(error) => panic!("the payload should be JSON: {error}"),
    }
}

#[tokio::test]
async fn every_persona_token_validates_through_the_oidc_plugin_in_strict_mode() {
    let (idp, _dir, ca_bundle) = idp_with_bundle().await;
    let plugin = production_plugin(&idp, &ca_bundle);

    let mut tokens = Vec::new();
    let mut rows = Vec::new();
    for persona in [
        Persona::Alice,
        Persona::Bob,
        Persona::Cara,
        Persona::WorkerA,
        Persona::WorkerB,
    ] {
        let token = idp.token(TestClaims::of(persona));
        let context = accepted(authenticate(&plugin, &token).await, &token);
        let serialized = identity_json(&context, &token);
        rows.push((
            serialized,
            context
                .bearer_token()
                .map(|bearer| bearer.expose_secret().to_owned()),
        ));
        tokens.push(token);
    }
    let [alice, bob, cara, worker_a, worker_b] = tokens.as_slice() else {
        panic!("one token per persona: {}", tokens.len());
    };

    assert_eq!(
        rows,
        vec![
            (
                json!({
                    "subject_id": "11000000-0000-4000-8000-000000000001",
                    "subject_type": EMPLOYEE,
                    "subject_tenant_id": "a0000000-0000-4000-8000-000000000001",
                    "token_scopes": [],
                }),
                Some(alice.clone()),
            ),
            (
                json!({
                    "subject_id": "11000000-0000-4000-8000-000000000002",
                    "subject_type": EMPLOYEE,
                    "subject_tenant_id": "a0000000-0000-4000-8000-000000000001",
                    "token_scopes": [],
                }),
                Some(bob.clone()),
            ),
            (
                json!({
                    "subject_id": "11000000-0000-4000-8000-000000000003",
                    "subject_type": EMPLOYEE,
                    "subject_tenant_id": "b0000000-0000-4000-8000-000000000002",
                    "token_scopes": [],
                }),
                Some(cara.clone()),
            ),
            (
                json!({
                    "subject_id": "22000000-0000-4000-8000-000000000001",
                    "subject_type": WORKER,
                    "subject_tenant_id": "a0000000-0000-4000-8000-000000000001",
                    "token_scopes": [],
                }),
                Some(worker_a.clone()),
            ),
            (
                json!({
                    "subject_id": "22000000-0000-4000-8000-000000000002",
                    "subject_type": WORKER,
                    "subject_tenant_id": "b0000000-0000-4000-8000-000000000002",
                    "token_scopes": [],
                }),
                Some(worker_b.clone()),
            ),
        ]
    );
}

#[tokio::test]
async fn every_bent_token_is_refused_by_the_oidc_plugin() {
    let (idp, _dir, ca_bundle) = idp_with_bundle().await;
    let foreign = within(TestIdp::spawn(REALM)).await;
    let plugin = production_plugin(&idp, &ca_bundle);
    let ten_minutes_ago = SystemTime::now()
        .checked_sub(Duration::from_secs(600))
        .expect("ten minutes ago is a valid time");

    let cases = [
        (
            "expired",
            idp.token(TestClaims::of(Persona::Alice).expires_at(ten_minutes_ago)),
        ),
        (
            "foreign issuer",
            foreign.token(TestClaims::of(Persona::Alice)),
        ),
        (
            "other audience",
            idp.token(TestClaims::of(Persona::Alice).audience("other")),
        ),
        (
            "no tenant",
            idp.token(TestClaims::of(Persona::Alice).without_tenant()),
        ),
        (
            "text subject",
            idp.token(TestClaims::of(Persona::Alice).subject_text("alice")),
        ),
        (
            "unknown key",
            idp.token(TestClaims::of(Persona::Alice).unknown_key()),
        ),
    ];
    let mut refusals = Vec::new();
    for (case, token) in cases {
        let AuthenticationOutcome::Rejected(rejection) = authenticate(&plugin, &token).await else {
            panic!("the {case} token should be refused");
        };
        refusals.push((case, rejection.reason.as_str()));
    }

    assert_eq!(
        refusals,
        vec![
            ("expired", "expired"),
            ("foreign issuer", "invalid"),
            ("other audience", "invalid"),
            ("no tenant", "invalid"),
            ("text subject", "invalid"),
            ("unknown key", "invalid"),
        ]
    );
}

#[tokio::test]
async fn the_token_endpoint_serves_the_platform_token_provider() {
    let (idp, _dir, ca_bundle) = idp_with_bundle().await;
    let plugin = production_plugin(&idp, &ca_bundle);
    let secret = Persona::WorkerA
        .client_secret()
        .expect("WorkerA has a client secret");
    let provider = worker_provider(&idp, &ca_bundle, "reports-worker-a", secret);

    let token = within(provider.get())
        .await
        .expect("the token endpoint should issue a token");
    let context = accepted(authenticate(&plugin, token.expose()).await, token.expose());
    within(provider.shutdown()).await;

    assert_eq!(
        (
            identity_json(&context, token.expose()),
            context
                .bearer_token()
                .map(|bearer| bearer.expose_secret().to_owned()),
        ),
        (
            json!({
                "subject_id": "22000000-0000-4000-8000-000000000001",
                "subject_type": WORKER,
                "subject_tenant_id": "a0000000-0000-4000-8000-000000000001",
                "token_scopes": [],
            }),
            Some(token.expose().to_owned()),
        )
    );
    assert_eq!(
        (
            idp.client_credentials_requests("reports-worker-a"),
            idp.client_credentials_requests("reports-worker-b"),
        ),
        (1, 0)
    );
}

#[tokio::test]
async fn a_client_token_lifetime_is_honoured() {
    let (idp, _dir, ca_bundle) = idp_with_bundle().await;
    idp.set_client_token_lifetime(Duration::from_secs(3));
    let secret = Persona::WorkerA
        .client_secret()
        .expect("WorkerA has a client secret");
    let provider = worker_provider(&idp, &ca_bundle, "reports-worker-a", secret);

    let token = within(provider.get())
        .await
        .expect("the token endpoint should issue a token");
    within(provider.shutdown()).await;

    let claims = token_payload(token.expose());
    let iat = claims["iat"].as_u64().expect("iat is a number");
    assert_eq!(
        claims,
        json!({
            "iss": idp.issuer(),
            "sub": "22000000-0000-4000-8000-000000000001",
            "tenant_id": "a0000000-0000-4000-8000-000000000001",
            "sub_type": WORKER,
            "aud": "expense-reports",
            "iat": iat,
            "exp": iat + 3,
        })
    );
}

#[tokio::test]
async fn a_refused_or_wrong_client_gets_401() {
    let (idp, _dir, ca_bundle) = idp_with_bundle().await;
    idp.refuse_client("reports-worker-b");
    let refused_client_secret = Persona::WorkerB
        .client_secret()
        .expect("WorkerB has a client secret");
    let known_secret = Persona::WorkerA
        .client_secret()
        .expect("WorkerA has a client secret");
    // The unknown client presents a known secret, so only the client id refuses it.
    let providers = [
        worker_provider(&idp, &ca_bundle, "reports-worker-b", refused_client_secret),
        worker_provider(&idp, &ca_bundle, "reports-worker-a", "not-the-secret"),
        worker_provider(&idp, &ca_bundle, "reports-worker-x", known_secret),
    ];

    let mut statuses = Vec::new();
    for provider in &providers {
        let result = within(provider.get()).await;
        within(provider.shutdown()).await;
        let Err(TokenError::HttpStatus {
            operation, status, ..
        }) = result
        else {
            panic!("the token request should be refused with an HTTP status: {result:?}");
        };
        statuses.push((operation, status.as_u16()));
    }

    assert_eq!(
        statuses,
        vec![
            (HttpOperation::TokenRequest, 401),
            (HttpOperation::TokenRequest, 401),
            (HttpOperation::TokenRequest, 401),
        ]
    );
    assert_eq!(
        (
            idp.client_credentials_requests("reports-worker-b"),
            idp.client_credentials_requests("reports-worker-a"),
            idp.client_credentials_requests("reports-worker-x"),
        ),
        (1, 1, 1)
    );
}

#[tokio::test]
async fn a_client_accepted_again_after_a_refusal_gets_a_token() {
    let (idp, _dir, ca_bundle) = idp_with_bundle().await;
    let secret = Persona::WorkerA
        .client_secret()
        .expect("WorkerA has a client secret");
    idp.refuse_client("reports-worker-a");
    let refused = worker_provider(&idp, &ca_bundle, "reports-worker-a", secret);
    let refused_result = within(refused.get()).await;
    within(refused.shutdown()).await;
    idp.accept_client("reports-worker-a");
    let accepted = worker_provider(&idp, &ca_bundle, "reports-worker-a", secret);
    let accepted_result = within(accepted.get()).await;
    within(accepted.shutdown()).await;

    let Err(TokenError::HttpStatus {
        operation, status, ..
    }) = refused_result
    else {
        panic!("the refused token request should fail with an HTTP status: {refused_result:?}");
    };
    let Ok(token) = accepted_result else {
        panic!("the accepted token request should get a token: {accepted_result:?}");
    };
    let claims = token_payload(token.expose());
    let iat = claims["iat"].as_u64().expect("iat is a number");
    assert_eq!(
        (
            (operation, status.as_u16()),
            claims,
            idp.client_credentials_requests("reports-worker-a"),
        ),
        (
            (HttpOperation::TokenRequest, 401),
            json!({
                "iss": idp.issuer(),
                "sub": "22000000-0000-4000-8000-000000000001",
                "tenant_id": "a0000000-0000-4000-8000-000000000001",
                "sub_type": WORKER,
                "aud": "expense-reports",
                "iat": iat,
                "exp": iat + 300,
            }),
            2,
        )
    );
}

#[tokio::test]
async fn a_stalled_client_is_counted_and_never_answered_while_another_gets_a_token() {
    let (idp, _dir, ca_bundle) = idp_with_bundle().await;
    idp.stall_client("reports-worker-a");
    let secret_a = Persona::WorkerA
        .client_secret()
        .expect("WorkerA has a client secret");
    let secret_b = Persona::WorkerB
        .client_secret()
        .expect("WorkerB has a client secret");
    let stalled = worker_provider(&idp, &ca_bundle, "reports-worker-a", secret_a);
    let answered = worker_provider(&idp, &ca_bundle, "reports-worker-b", secret_b);

    let (stalled_result, answered_result) = tokio::join!(
        tokio::time::timeout(STALL_WINDOW, stalled.get()),
        within(answered.get()),
    );
    within(stalled.shutdown()).await;
    within(answered.shutdown()).await;

    let Ok(token) = answered_result else {
        panic!("the other client should get a token: {answered_result:?}");
    };
    let claims = token_payload(token.expose());
    let iat = claims["iat"].as_u64().expect("iat is a number");
    assert_eq!(
        (
            stalled_result.is_err(),
            claims,
            idp.client_credentials_requests("reports-worker-a"),
            idp.client_credentials_requests("reports-worker-b"),
        ),
        (
            true,
            json!({
                "iss": idp.issuer(),
                "sub": "22000000-0000-4000-8000-000000000002",
                "tenant_id": "b0000000-0000-4000-8000-000000000002",
                "sub_type": WORKER,
                "aud": "expense-reports",
                "iat": iat,
                "exp": iat + 300,
            }),
            1,
            1,
        )
    );
}

#[tokio::test]
async fn the_discovery_document_names_the_issuer_jwks_and_token_endpoint() {
    let (idp, _dir, ca_bundle) = idp_with_bundle().await;
    let pem = std::fs::read(&ca_bundle).expect("the CA bundle should be readable");
    let client = HttpClientBuilder::new()
        .add_root_certificates_pem(&pem)
        .expect("the CA bundle should parse")
        .build()
        .expect("the HTTP client should build");
    let issuer = idp.issuer();

    let response = within(
        client
            .get(&format!("{issuer}/.well-known/openid-configuration"))
            .send(),
    )
    .await
    .expect("the discovery request should be answered")
    .error_for_status()
    .expect("the discovery request should succeed");
    let body: serde_json::Value = within(response.json())
        .await
        .expect("the discovery document should be JSON");

    assert_eq!(
        body,
        json!({
            "issuer": issuer,
            "jwks_uri": format!("{issuer}/protocol/openid-connect/certs"),
            "token_endpoint": format!("{issuer}/protocol/openid-connect/token"),
        })
    );
}

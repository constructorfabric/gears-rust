//! A mock `IdP` for the OIDC backend: discovery, JWKS and a token endpoint that counts its
//! POSTs and issues a distinct signed token per POST, valid for a configurable lifetime.
//! The endpoint can hold POSTs ([`MockIdp::hold`]), repeat its last token byte for byte
//! ([`MockIdp::repeat`]) and refuse the client ([`MockIdp::revoke`]).
//!
//! Reduced from `oidc-authn-plugin/tests/common` (key material, signing, mocks, plugin
//! builder); the TLS `IdP` there is not needed here.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use httpmock::prelude::{GET, HttpMockRequest, HttpMockResponse, MockServer, POST};
use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use oidc_authn_plugin::authenticate::OidcAuthNPlugin;
use oidc_authn_plugin::claim_mapper;
use oidc_authn_plugin::config::{
    CircuitBreakerConfig, IssuerTrustConfig, JwtValidationConfig, OidcPluginConfig,
    RetryPolicyConfig, S2sConfig, TrustedIssuerEntry, TrustedIssuerInput,
};
use oidc_authn_plugin::domain::metrics::AuthNMetrics;
use oidc_authn_plugin::infra::idp_http::IdpHttpClient;
use oidc_authn_plugin::infra::runtime::build_oidc_authn_plugin_allowing_insecure_http_for_tests;
use serde_json::json;

/// A client the token endpoint issues to; any client id presenting [`CLIENT_SECRET`] is known.
pub const CLIENT_ID: &str = "svc-remote";
/// The secret every known client presents.
pub const CLIENT_SECRET: &str = "svc-remote-secret";
const KID: &str = "remote-fixture-key";
const REALM: &str = "realms/platform";

struct KeyMaterial {
    encoding_key: EncodingKey,
    jwks_json: String,
}

fn key_material() -> &'static KeyMaterial {
    static KEY: OnceLock<KeyMaterial> = OnceLock::new();
    KEY.get_or_init(|| {
        let signing_key =
            rcgen::KeyPair::generate_for(&rcgen::PKCS_RSA_SHA256).expect("a test RSA key");
        let encoding_key =
            EncodingKey::from_rsa_pem(signing_key.serialize_pem().as_bytes()).expect("PEM key");
        let mut jwk = Jwk::from_encoding_key(&encoding_key, Algorithm::RS256).expect("JWK");
        jwk.common.key_id = Some(KID.to_owned());
        jwk.common.public_key_use = Some(PublicKeyUse::Signature);
        let jwks_json = serde_json::to_string(&JwkSet { keys: vec![jwk] }).expect("JWKS");
        KeyMaterial {
            encoding_key,
            jwks_json,
        }
    })
}

fn sign(claims: &serde_json::Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(KID.to_owned());
    jsonwebtoken::encode(&header, claims, &key_material().encoding_key).expect("a signed JWT")
}

fn json_response(status: u16, body: &serde_json::Value) -> HttpMockResponse {
    HttpMockResponse::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(body.to_string())
        .build()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Holds token-endpoint POSTs while closed. Open by default.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn set(&self, held: bool) {
        *self.0.0.lock().expect("gate") = held;
        self.0.1.notify_all();
    }

    /// Wait while held, bounded so a failed test never hangs the mock server.
    fn pass(&self) {
        let (held, released) = &*self.0;
        let guard = held.lock().expect("gate");
        let (_guard, _timed_out) = released
            .wait_timeout_while(guard, Duration::from_secs(15), |held| *held)
            .expect("gate");
    }
}

/// How the token endpoint answers, switchable at run time.
#[derive(Default)]
struct Behaviour {
    gate: Gate,
    /// Answer the last issued response again, byte for byte.
    repeat: AtomicBool,
    /// Refuse every client (`invalid_client`).
    revoked: AtomicBool,
    last: Mutex<Option<serde_json::Value>>,
}

/// The mock `IdP` and its token-endpoint POST counter.
pub struct MockIdp {
    server: MockServer,
    posts: Arc<AtomicUsize>,
    /// The POST count, published by the endpoint as each POST arrives.
    arrived: tokio::sync::watch::Receiver<usize>,
    behaviour: Arc<Behaviour>,
}

impl MockIdp {
    /// Serve discovery, JWKS and a token endpoint issuing tokens valid for `lifetime`.
    pub fn spawn(lifetime: Duration) -> Self {
        let server = MockServer::start();
        let base_url = server.base_url();
        let discovered = base_url.clone();
        server.mock(move |when, then| {
            when.method(GET)
                .path_suffix("/.well-known/openid-configuration");
            then.respond_with(move |req: &HttpMockRequest| {
                let path = req.uri().path().to_owned();
                let issuer = format!(
                    "{discovered}{}",
                    path.strip_suffix("/.well-known/openid-configuration")
                        .unwrap_or("")
                );
                json_response(
                    200,
                    &json!({
                        "issuer": issuer,
                        "jwks_uri": format!("{issuer}/protocol/openid-connect/certs"),
                        "token_endpoint": format!("{issuer}/protocol/openid-connect/token"),
                    }),
                )
            });
        });
        server.mock(|when, then| {
            when.method(GET)
                .path_suffix("/protocol/openid-connect/certs");
            then.respond_with(|_: &HttpMockRequest| {
                HttpMockResponse::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(key_material().jwks_json.clone())
                    .build()
            });
        });
        let posts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&posts);
        let (announce, arrived) = tokio::sync::watch::channel(0_usize);
        let behaviour = Arc::new(Behaviour::default());
        let endpoint = Arc::clone(&behaviour);
        let serial = AtomicU64::new(0);
        let issuer = format!("{base_url}/{REALM}");
        server.mock(move |when, then| {
            when.method(POST)
                .path_suffix("/protocol/openid-connect/token");
            then.respond_with(move |req: &HttpMockRequest| {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                announce.send_modify(|count| *count = (*count).max(n));
                endpoint.gate.pass();
                let params: std::collections::HashMap<String, String> =
                    serde_urlencoded::from_bytes(req.body_ref()).unwrap_or_default();
                let client_id = params.get("client_id").cloned().unwrap_or_default();
                let known = !client_id.is_empty()
                    && params.get("client_secret").map(String::as_str) == Some(CLIENT_SECRET)
                    && !endpoint.revoked.load(Ordering::SeqCst);
                if !known {
                    return json_response(401, &json!({ "error": "invalid_client" }));
                }
                let mut last = endpoint.last.lock().expect("last response");
                if endpoint.repeat.load(Ordering::SeqCst)
                    && let Some(body) = last.as_ref()
                {
                    return json_response(200, body);
                }
                let n = serial.fetch_add(1, Ordering::SeqCst) + 1;
                let claims = json!({
                    "sub": "550e8400-e29b-41d4-a716-446655440333",
                    "iss": issuer,
                    "exp": unix_now() + lifetime.as_secs(),
                    "client_id": client_id,
                    "tenant_id": "550e8400-e29b-41d4-a716-446655440222",
                    "jti": format!("token-{n}"),
                });
                let body = json!({
                    "access_token": sign(&claims),
                    "token_type": "Bearer",
                    "expires_in": lifetime.as_secs(),
                });
                *last = Some(body.clone());
                json_response(200, &body)
            });
        });
        Self {
            server,
            posts,
            arrived,
            behaviour,
        }
    }

    /// Hold every POST from now on (each is counted on arrival), until [`Self::release`].
    pub fn hold(&self) {
        self.behaviour.gate.set(true);
    }

    /// Let held and later POSTs through.
    pub fn release(&self) {
        self.behaviour.gate.set(false);
    }

    /// Answer every POST with the last issued response, byte for byte, while `on`.
    pub fn repeat(&self, on: bool) {
        self.behaviour.repeat.store(on, Ordering::SeqCst);
    }

    /// Refuse every client from now on (`invalid_client`).
    pub fn revoke(&self) {
        self.behaviour.revoked.store(true, Ordering::SeqCst);
    }

    /// Wait until the token endpoint has received `n` POSTs, as it announces each arrival.
    pub async fn until_posts(&self, n: usize) {
        let mut arrived = self.arrived.clone();
        tokio::time::timeout(
            Duration::from_secs(10),
            arrived.wait_for(|count| *count >= n),
        )
        .await
        .expect("the IdP receives the POST")
        .expect("the IdP is running");
    }

    /// Token-endpoint POSTs so far.
    pub fn posts(&self) -> usize {
        self.posts.load(Ordering::SeqCst)
    }

    /// The OIDC backend with its S2S issuer on this `IdP`, caching up to 100 tokens for up to
    /// `token_cache_ttl` each.
    pub fn plugin(&self, token_cache_ttl: Duration) -> Arc<OidcAuthNPlugin> {
        self.plugin_with(token_cache_ttl, 100)
    }

    /// [`Self::plugin`], storing at most `max_entries` tokens.
    pub fn plugin_with(
        &self,
        token_cache_ttl: Duration,
        max_entries: usize,
    ) -> Arc<OidcAuthNPlugin> {
        let issuer = format!("{}/{REALM}", self.server.base_url());
        let trust =
            IssuerTrustConfig::from_inputs_allowing_insecure_http_for_tests([TrustedIssuerInput {
                entry: TrustedIssuerEntry::Issuer(issuer.clone()),
                discovery_url: None,
                expected_audience: Vec::new(),
                jose_typ: None,
                clock_skew_leeway_secs: None,
            }])
            .expect("issuer trust");
        let config = OidcPluginConfig {
            vendor: "cf".to_owned(),
            priority: 1,
            claim_mapper: claim_mapper::default_config(),
            s2s_claim_mapper: claim_mapper::default_config(),
            claim_mapper_options: claim_mapper::ClaimMapperOptions::default(),
            s2s_default_subject_type: toolkit_gts::gts_id!("cf.core.security.subject_user.v1~")
                .to_owned(),
            authenticate_result_cache_ttl: Duration::from_secs(30),
            circuit_breaker: Some(CircuitBreakerConfig {
                failure_threshold: 5,
                reset_timeout_secs: 30,
            }),
            retry_policy: RetryPolicyConfig {
                max_retries: 0,
                backoff_base_ms: 2,
                backoff_factor: 50,
                max_backoff: Duration::from_secs(2),
                jitter: true,
            },
            s2s: S2sConfig {
                discovery_url: url::Url::parse(&issuer).expect("issuer URL"),
                token_cache_ttl_secs: token_cache_ttl.as_secs(),
                token_cache_max_entries: max_entries,
            },
        };
        let jwt = JwtValidationConfig {
            supported_algorithms: vec![Algorithm::RS256],
            clock_skew_leeway_secs: 0,
            require_audience: false,
            expected_audience: Vec::new(),
            jwks_cache_ttl_secs: 3600,
            jwks_stale_ttl_secs: 86_400,
            jwks_max_entries: 64,
            jwks_refresh_on_unknown_kid: true,
            jwks_refresh_min_interval_secs: 30,
            discovery_cache_ttl_secs: 3600,
            discovery_max_entries: 64,
        };
        let metrics = Arc::new(AuthNMetrics::new(&opentelemetry::global::meter(
            "authn-resolver.remote-fixture",
        )));
        Arc::new(
            build_oidc_authn_plugin_allowing_insecure_http_for_tests(
                jwt,
                trust,
                config,
                IdpHttpClient::insecure_for_tests(),
                metrics,
            )
            .expect("a valid OIDC plugin config"),
        )
    }
}

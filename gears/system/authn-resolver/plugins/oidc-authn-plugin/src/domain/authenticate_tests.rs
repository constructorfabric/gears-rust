use std::sync::Arc;
use toolkit_gts::gts_id;

use async_trait::async_trait;
use authn_resolver_sdk::{ClientCredentialsRequest, RejectionReason};
use jsonwebtoken::jwk::JwkSet;
use url::Url;

use super::*;
use crate::config::INSTANCE_SUFFIX;
use crate::domain::metrics::test_harness::MetricsHarness;
use crate::domain::ports::{
    ClientCredentialsExchanger, IssuedAccessToken, JwksProvider, TokenEndpointAnswer,
};

use crate::test_support::test_fixtures::{
    TEST_ISSUER, TEST_KID, future_exp, sign_jwt, test_jwk_json,
};

const TEST_S2S_DEFAULT_SUBJECT_TYPE: &str = gts_id!("cf.core.security.subject_user.v1~");

fn test_issuer_trust() -> IssuerTrustConfig {
    IssuerTrustConfig::from_exact_issuers(vec![TEST_ISSUER.to_owned()])
        .expect("trust config should build")
}

fn base_jwt_validation_config() -> JwtValidationConfig {
    JwtValidationConfig {
        supported_algorithms: vec![
            jsonwebtoken::Algorithm::RS256,
            jsonwebtoken::Algorithm::ES256,
        ],
        clock_skew_leeway_secs: 60,
        require_audience: false,
        expected_audience: Vec::new(),
        jwks_cache_ttl_secs: 3600,
        jwks_stale_ttl_secs: 86_400,
        jwks_max_entries: 64,
        jwks_refresh_on_unknown_kid: true,
        jwks_refresh_min_interval_secs: 30,
        discovery_cache_ttl_secs: 3600,
        discovery_max_entries: 64,
    }
}

struct StaticJwksProvider {
    jwks: Option<Arc<JwkSet>>,
}

impl StaticJwksProvider {
    fn available() -> Self {
        let jwks: JwkSet = serde_json::from_str(test_jwk_json()).expect("test JWKS should parse");
        Self {
            jwks: Some(Arc::new(jwks)),
        }
    }

    fn unavailable() -> Self {
        Self { jwks: None }
    }
}

#[async_trait]
impl JwksProvider for StaticJwksProvider {
    async fn get_jwks(
        &self,
        _issuer: &str,
        _discovery_base: &Url,
    ) -> Result<Arc<JwkSet>, AuthNError> {
        self.jwks
            .as_ref()
            .map(Arc::clone)
            .ok_or(AuthNError::IdpUnreachable)
    }

    async fn force_refresh(
        &self,
        issuer: &str,
        discovery_base: &Url,
    ) -> Result<Arc<JwkSet>, AuthNError> {
        self.get_jwks(issuer, discovery_base).await
    }
}

struct DisabledTokenExchanger;

#[async_trait]
impl ClientCredentialsExchanger for DisabledTokenExchanger {
    async fn exchange(
        &self,
        _request: &ClientCredentialsRequest,
        _issuer_trust: &IssuerTrustConfig,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        Err(AuthNError::TokenEndpointNotConfigured)
    }
}

/// Answer `authenticate` through the backend contract.
async fn backend_authenticate(
    plugin: &OidcAuthNPlugin,
    token: &str,
) -> Result<AuthenticationOutcome, CanonicalError> {
    AuthNResolverPluginBackend::authenticate(
        plugin,
        PlatformSecurityContext::outbound_marker(),
        AuthenticationRequest::new(token),
    )
    .await
}

fn authenticated(outcome: Result<AuthenticationOutcome, CanonicalError>) -> AuthenticationResult {
    match outcome {
        Ok(AuthenticationOutcome::Authenticated(result)) => result,
        other => panic!("expected Authenticated, got {other:?}"),
    }
}

fn rejection(outcome: Result<AuthenticationOutcome, CanonicalError>) -> RejectionReason {
    match outcome {
        Ok(AuthenticationOutcome::Rejected(rejection)) => rejection.reason,
        other => panic!("expected Rejected, got {other:?}"),
    }
}

fn make_plugin() -> OidcAuthNPlugin {
    OidcAuthNPluginBuilder::new(
        base_jwt_validation_config(),
        test_issuer_trust(),
        TEST_S2S_DEFAULT_SUBJECT_TYPE.to_owned(),
    )
    .build(
        Arc::new(StaticJwksProvider::available()),
        Arc::new(DisabledTokenExchanger),
        MetricsHarness::new().metrics(),
    )
}

fn sign_valid_jwt() -> String {
    let claims = serde_json::json!({
        "sub": "550e8400-e29b-41d4-a716-446655440000",
        "iss": TEST_ISSUER,
        "exp": future_exp(),
        "tenant_id": "550e8400-e29b-41d4-a716-446655440111",
    });
    sign_jwt(&claims, Some(TEST_KID))
}

fn jwt_plugin_with_jwks_provider(
    provider: StaticJwksProvider,
) -> (OidcAuthNPlugin, MetricsHarness) {
    let jwt_config = base_jwt_validation_config();
    let metrics = MetricsHarness::new();

    (
        OidcAuthNPluginBuilder::new(
            jwt_config,
            test_issuer_trust(),
            TEST_S2S_DEFAULT_SUBJECT_TYPE.to_owned(),
        )
        .build(
            Arc::new(provider),
            Arc::new(DisabledTokenExchanger),
            metrics.metrics(),
        ),
        metrics,
    )
}

#[tokio::test]
async fn test_opaque_token_rejected_without_network() {
    let result = make_plugin().authenticate("opaque-no-dots").await;
    assert_eq!(
        result.unwrap_err(),
        AuthNError::UnsupportedTokenFormat,
        "opaque token -> UnsupportedTokenFormat immediately"
    );
}

#[tokio::test]
async fn test_authenticate_validates_with_jwks_provider() {
    let (plugin, _) = jwt_plugin_with_jwks_provider(StaticJwksProvider::available());
    let token = sign_valid_jwt();
    authenticated(backend_authenticate(&plugin, &token).await);
}

#[tokio::test]
async fn test_jwks_provider_unavailable_returns_service_unavailable() {
    let (plugin, harness) = jwt_plugin_with_jwks_provider(StaticJwksProvider::unavailable());
    let token = sign_valid_jwt();

    let result = backend_authenticate(&plugin, &token).await;

    assert!(
        matches!(result, Err(CanonicalError::ServiceUnavailable { .. })),
        "cold cache with IdP unreachable should fail closed with ServiceUnavailable: {result:?}"
    );

    harness.force_flush();
    let failures = harness.counter_value(
        crate::domain::metrics::AUTHN_REQUEST_FAILURES_TOTAL,
        &[("reason", "service_unavailable")],
    );
    assert!(failures >= 1, "request failure counter should increase");
}

#[tokio::test]
async fn metrics_increment_for_successful_jwt_validation() {
    let (plugin, harness) = jwt_plugin_with_jwks_provider(StaticJwksProvider::available());
    let token = sign_valid_jwt();
    let result = backend_authenticate(&plugin, &token).await;
    assert!(result.is_ok(), "JWT path should succeed: {result:?}");

    harness.force_flush();

    let request_duration_samples = harness.histogram_count(
        crate::domain::metrics::AUTHN_REQUEST_SUCCESS_DURATION_SECONDS,
        &[],
    );
    let after_hist = harness.histogram_count(
        crate::domain::metrics::AUTHN_JWT_VALIDATION_DURATION_SECONDS,
        &[],
    );

    assert!(
        request_duration_samples >= 1,
        "successful request duration histogram should record at least one sample"
    );
    assert!(
        after_hist >= 1,
        "JWT validation histogram should record at least one sample"
    );
}

#[test]
fn register_uses_canonical_instance_scope() {
    let hub = ClientHub::new();
    let plugin = Arc::new(make_plugin());
    let registered_scope = plugin.register(&hub).expect("registration should succeed");
    let instance_id = AuthNResolverPluginSpecV1::gts_make_instance_id(INSTANCE_SUFFIX);
    let expected_scope = ClientScope::gts_id(instance_id.as_ref());
    assert_eq!(
        registered_scope.as_str(),
        expected_scope.as_str(),
        "registration scope should be canonical plugin instance ID"
    );
    assert!(
        hub.try_get_scoped::<dyn AuthNResolverPluginBackend>(&registered_scope)
            .is_some(),
        "registered scope should resolve a plugin client from ClientHub"
    );
}

#[test]
fn jwt_claims_to_map_includes_all_populated_fields() {
    let jwt_claims = JwtClaims {
        sub: "sub-val".to_owned(),
        iss: "iss-val".to_owned(),
        exp: 12345,
        iat: Some(67890),
        aud: Some(serde_json::Value::String("aud-val".to_owned())),
        azp: Some("azp-val".to_owned()),
        client_id: Some("client-val".to_owned()),
        tenant_id: Some("tenant-val".to_owned()),
        user_type: Some("type-val".to_owned()),
        scope: Some("scope-val".to_owned()),
        extra: serde_json::Map::new(),
    };
    let map = super::jwt_claims_to_map(jwt_claims);
    assert_eq!(
        map.len(),
        10,
        "all JwtClaims fields must be present when set; \
         if you added a field to JwtClaims, update this assertion"
    );
}

#[test]
fn jwt_claims_to_map_produces_correct_entries() {
    let jwt_claims = JwtClaims {
        sub: "550e8400-e29b-41d4-a716-446655440000".to_owned(),
        iss: "https://oidc.example.com/realms/platform".to_owned(),
        exp: 9_999_999_999,
        iat: None,
        aud: None,
        azp: Some("cyber-fabric-portal".to_owned()),
        client_id: None,
        tenant_id: Some("tenant-abc".to_owned()),
        user_type: None,
        scope: Some("read write".to_owned()),
        extra: serde_json::Map::new(),
    };
    let map = super::jwt_claims_to_map(jwt_claims);
    assert_eq!(
        map.get("sub").and_then(|v| v.as_str()),
        Some("550e8400-e29b-41d4-a716-446655440000")
    );
    assert_eq!(
        map.get("iss").and_then(|v| v.as_str()),
        Some("https://oidc.example.com/realms/platform")
    );
    assert_eq!(
        map.get("exp").and_then(serde_json::Value::as_u64),
        Some(9_999_999_999)
    );
    assert_eq!(
        map.get("azp").and_then(|v| v.as_str()),
        Some("cyber-fabric-portal")
    );
    assert_eq!(
        map.get("tenant_id").and_then(|v| v.as_str()),
        Some("tenant-abc")
    );
    assert_eq!(
        map.get("scope").and_then(|v| v.as_str()),
        Some("read write")
    );
    assert!(map.get("aud").is_none(), "None fields should be omitted");
    assert!(
        map.get("client_id").is_none(),
        "None fields should be omitted"
    );
    assert!(
        map.get("user_type").is_none(),
        "None fields should be omitted"
    );
}

#[test]
fn non_standard_claims_survive_into_map() {
    // Cap tokens carry claims under names the struct does not declare
    // (`subject_tenant`, `scopes`, `context_tenant`). They must be preserved via
    // `extra` so claim mapping can be configured to read them.
    let payload = serde_json::json!({
        "sub": "550e8400-e29b-41d4-a716-446655440000",
        "iss": "https://core.example/issuers/cap",
        "exp": 9_999_999_999u64,
        "subject_tenant": "11111111-1111-1111-1111-111111111111",
        "scopes": "rms.read rms.write",
        "context_tenant": "22222222-2222-2222-2222-222222222222"
    });
    let jwt_claims: JwtClaims =
        serde_json::from_value(payload).expect("cap claims should deserialize");
    let map = super::jwt_claims_to_map(jwt_claims);
    assert_eq!(
        map.get("subject_tenant").and_then(|v| v.as_str()),
        Some("11111111-1111-1111-1111-111111111111"),
        "non-standard claim must survive the JwtClaims round-trip"
    );
    assert_eq!(
        map.get("scopes").and_then(|v| v.as_str()),
        Some("rms.read rms.write")
    );
    assert_eq!(
        map.get("context_tenant").and_then(|v| v.as_str()),
        Some("22222222-2222-2222-2222-222222222222")
    );
    // Standard fields still decode into their own slots, not `extra`.
    assert_eq!(
        map.get("exp").and_then(serde_json::Value::as_u64),
        Some(9_999_999_999)
    );
}

#[tokio::test]
async fn concurrent_authenticate_calls_all_succeed() {
    let (plugin, _) = jwt_plugin_with_jwks_provider(StaticJwksProvider::available());
    let plugin = Arc::new(plugin);
    let mut handles = Vec::new();
    for _ in 0..20 {
        let p = Arc::clone(&plugin);
        let token = sign_valid_jwt();
        handles.push(tokio::spawn(async move {
            backend_authenticate(p.as_ref(), &token).await
        }));
    }

    for handle in handles {
        authenticated(handle.await.expect("task should not panic"));
    }
}

#[tokio::test]
async fn es256_token_authenticates_with_ec_jwk() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use toolkit_security::crypto::signature::EcdsaP256KeyPair;
    let bytes = EcdsaP256KeyPair::generate_pkcs8().unwrap();
    let pair = EcdsaP256KeyPair::from_pkcs8(&bytes).unwrap();
    let point = pair.public_key();
    let jwks: JwkSet = serde_json::from_value(serde_json::json!({"keys": [{
        "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": TEST_KID,
        "x": URL_SAFE_NO_PAD.encode(&point[1..33]), "y": URL_SAFE_NO_PAD.encode(&point[33..]),
    }]}))
    .unwrap();
    let (plugin, _) = jwt_plugin_with_jwks_provider(StaticJwksProvider {
        jwks: Some(Arc::new(jwks)),
    });
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some(TEST_KID.to_owned());
    let claims = serde_json::json!({
        "sub": "550e8400-e29b-41d4-a716-446655440000", "iss": TEST_ISSUER,
        "exp": future_exp(), "tenant_id": "550e8400-e29b-41d4-a716-446655440111",
    });
    // Independent AWS-LC JWT signing oracle; production verification uses the facade.
    let token = jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_ec_der(&bytes),
    )
    .unwrap();
    authenticated(backend_authenticate(&plugin, &token).await);
    let (message, signature) = token.rsplit_once('.').unwrap();
    let mut signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
    signature[0] ^= 1;
    let tampered = format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature));
    assert!(matches!(backend_authenticate(&plugin, &tampered).await,
        Ok(AuthenticationOutcome::Rejected(r)) if r.reason == RejectionReason::Invalid
            && r.cache == CachePolicy::NoStore));
}

// --- Inbound policy -------------------------------------------------------

const SUBJECT: &str = "550e8400-e29b-41d4-a716-446655440000";
const TENANT: &str = "550e8400-e29b-41d4-a716-446655440111";

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs()
}

fn jwt_expiring_at(exp: u64) -> String {
    sign_jwt(
        &serde_json::json!({ "sub": SUBJECT, "iss": TEST_ISSUER, "exp": exp, "tenant_id": TENANT }),
        Some(TEST_KID),
    )
}

fn plugin_with_result_ttl(ttl: Duration) -> OidcAuthNPlugin {
    OidcAuthNPluginBuilder::new(
        base_jwt_validation_config(),
        test_issuer_trust(),
        TEST_S2S_DEFAULT_SUBJECT_TYPE.to_owned(),
    )
    .authenticate_result_cache_ttl(ttl)
    .build(
        Arc::new(StaticJwksProvider::available()),
        Arc::new(DisabledTokenExchanger),
        MetricsHarness::new().metrics(),
    )
}

fn max_age(cache: &CachePolicy) -> Duration {
    match cache {
        CachePolicy::MaxAge(age) => *age,
        other => panic!("expected MaxAge, got {other:?}"),
    }
}

#[tokio::test]
async fn a_valid_jwt_is_reusable_for_30s_by_default_and_carries_its_expiry() {
    let exp = now_secs() + 3600;
    let result = authenticated(backend_authenticate(&make_plugin(), &jwt_expiring_at(exp)).await);

    let age = max_age(&result.cache);
    assert!(
        age <= Duration::from_secs(30) && age > Duration::from_secs(25),
        "{age:?}"
    );
    assert_eq!(
        result
            .security_context
            .expires_at
            .map(UtcDateTime::unix_timestamp),
        Some(i64::try_from(exp).unwrap())
    );
    assert!(
        result.access_token.is_none(),
        "inbound never returns a token"
    );
}

#[tokio::test]
async fn a_zero_result_ttl_answers_no_store() {
    let plugin = plugin_with_result_ttl(Duration::ZERO);
    let result =
        authenticated(backend_authenticate(&plugin, &jwt_expiring_at(now_secs() + 3600)).await);
    assert!(matches!(result.cache, CachePolicy::NoStore));
}

#[test]
fn the_builder_caps_the_result_ttl_at_300s() {
    let plugin = plugin_with_result_ttl(Duration::from_secs(3600));
    assert_eq!(
        plugin.authenticate_result_cache_ttl,
        MAX_AUTHENTICATE_RESULT_CACHE_TTL
    );
}

#[tokio::test]
async fn reuse_never_outlives_the_jwt_exp() {
    let plugin = plugin_with_result_ttl(Duration::from_secs(300));
    let result =
        authenticated(backend_authenticate(&plugin, &jwt_expiring_at(now_secs() + 20)).await);
    assert!(max_age(&result.cache) <= Duration::from_secs(20));
}

#[tokio::test]
async fn an_expired_jwt_is_rejected_as_expired() {
    let reason =
        rejection(backend_authenticate(&make_plugin(), &jwt_expiring_at(now_secs() - 3600)).await);
    assert_eq!(reason, RejectionReason::Expired);
}

#[tokio::test]
async fn a_jwt_expired_inside_the_skew_leeway_is_rejected_as_expired() {
    for ttl in [Duration::ZERO, Duration::from_secs(30)] {
        let plugin = plugin_with_result_ttl(ttl);
        let reason =
            rejection(backend_authenticate(&plugin, &jwt_expiring_at(now_secs() - 10)).await);
        assert_eq!(reason, RejectionReason::Expired, "ttl {ttl:?}");
    }
}

#[tokio::test]
async fn stable_rejections_honor_the_configured_result_ttl() {
    let expired = jwt_expiring_at(now_secs() - 3600);
    for ttl in [Duration::ZERO, Duration::from_secs(15)] {
        let plugin = plugin_with_result_ttl(ttl);
        for (token, reason) in [
            ("opaque-no-dots", RejectionReason::Invalid),
            (expired.as_str(), RejectionReason::Expired),
        ] {
            let Ok(AuthenticationOutcome::Rejected(r)) = backend_authenticate(&plugin, token).await
            else {
                panic!("expected a rejection");
            };
            assert_eq!(r.reason, reason);
            if ttl.is_zero() {
                assert_eq!(r.cache, CachePolicy::NoStore);
            } else {
                let age = max_age(&r.cache);
                assert!(!age.is_zero() && age <= ttl);
            }
        }
    }
}

#[tokio::test]
async fn an_unrepresentable_exp_is_rejected_as_invalid() {
    let reason =
        rejection(backend_authenticate(&make_plugin(), &jwt_expiring_at(300_000_000_000)).await);
    assert_eq!(reason, RejectionReason::Invalid);
}

#[test]
fn the_cache_policy_counts_from_the_start_of_validation() {
    let now = UtcDateTime::from_unix_timestamp(1_000_000).unwrap();
    let exp = now + time::Duration::hours(1);
    let ten = Duration::from_secs(10);
    assert!(matches!(
        authenticate_cache_policy(Duration::from_secs(30), ten, exp, now),
        Ok(CachePolicy::MaxAge(age)) if age == Duration::from_secs(20)
    ));
    assert!(matches!(
        authenticate_cache_policy(Duration::from_secs(5), ten, exp, now),
        Ok(CachePolicy::NoStore)
    ));
    assert!(matches!(
        authenticate_cache_policy(Duration::ZERO, Duration::ZERO, exp, now),
        Ok(CachePolicy::NoStore)
    ));
}

/// C-2: the elapsed validation time is monotonic, so a wall clock set back
/// during validation cannot stretch the reuse past the configured TTL; the
/// JWT `exp` still caps it.
#[test]
fn the_cache_policy_never_exceeds_the_ttl_and_stops_at_exp() {
    let now = UtcDateTime::from_unix_timestamp(1_000_000).unwrap();
    let ttl = Duration::from_secs(30);
    let one = Duration::from_secs(1);
    assert!(matches!(
        authenticate_cache_policy(ttl, one, now + time::Duration::hours(1), now),
        Ok(CachePolicy::MaxAge(age)) if age == Duration::from_secs(29)
    ));
    assert!(matches!(
        authenticate_cache_policy(ttl, one, now + time::Duration::seconds(7), now),
        Ok(CachePolicy::MaxAge(age)) if age == Duration::from_secs(7)
    ));
    assert!(
        matches!(
            authenticate_cache_policy(ttl, one, now, now),
            Err(AuthNError::TokenExpired)
        ),
        "at exp the token is no longer authenticated"
    );
}

#[test]
fn an_exchanged_token_lives_until_the_earlier_of_exp_and_expires_in() {
    let wall = UtcDateTime::from_unix_timestamp(1_000_000).unwrap();
    let now = Instant::now();
    let exp = wall + time::Duration::hours(1);

    let (at, left) =
        exchange_lifetime(exp, Some(Duration::from_secs(600)), now, now, wall).unwrap();
    assert_eq!(
        (at, left),
        (wall + time::Duration::minutes(10), Duration::from_secs(600))
    );

    let (at, left) =
        exchange_lifetime(exp, Some(Duration::from_secs(7200)), now, now, wall).unwrap();
    assert_eq!((at, left), (exp, Duration::from_secs(3600)));

    let (at, left) = exchange_lifetime(exp, None, now, now, wall).unwrap();
    assert_eq!((at, left), (exp, Duration::from_secs(3600)));

    assert!(matches!(
        exchange_lifetime(exp, Some(Duration::ZERO), now, now, wall),
        Err(AuthNError::TokenExpired)
    ));
    assert!(matches!(
        exchange_lifetime(wall, None, now, now, wall),
        Err(AuthNError::TokenExpired)
    ));
}

/// `expires_in` counts from the request: the time the answer took is
/// already spent, and an answer slower than its lifetime is expired.
#[test]
fn an_exchanged_token_loses_the_time_its_answer_took() {
    let wall = UtcDateTime::from_unix_timestamp(1_000_000).unwrap();
    let requested_at = Instant::now();
    let exp = wall + time::Duration::hours(1);
    let expires_in = Some(Duration::from_secs(600));

    let now = requested_at + Duration::from_secs(100);
    let (at, left) = exchange_lifetime(exp, expires_in, requested_at, now, wall).unwrap();
    assert_eq!(
        (at, left),
        (
            wall + time::Duration::seconds(500),
            Duration::from_secs(500)
        )
    );

    for elapsed in [600, 601] {
        let now = requested_at + Duration::from_secs(elapsed);
        assert!(
            matches!(
                exchange_lifetime(exp, expires_in, requested_at, now, wall),
                Err(AuthNError::TokenExpired)
            ),
            "{elapsed}s"
        );
    }
}

// --- S2S exchange ---------------------------------------------------------

/// A token endpoint answering from a script, counting its calls.
#[derive(Default)]
struct ScriptedExchanger {
    calls: std::sync::atomic::AtomicUsize,
    answers: std::sync::Mutex<Vec<Result<TokenEndpointAnswer, AuthNError>>>,
}

impl ScriptedExchanger {
    fn new(answers: Vec<Result<TokenEndpointAnswer, AuthNError>>) -> Arc<Self> {
        Arc::new(Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            answers: std::sync::Mutex::new(answers.into_iter().rev().collect()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ClientCredentialsExchanger for ScriptedExchanger {
    async fn exchange(
        &self,
        _request: &ClientCredentialsRequest,
        _issuer_trust: &IssuerTrustConfig,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.answers
            .lock()
            .unwrap()
            .pop()
            .expect("an unscripted token request")
    }
}

fn token_answer(token: String, expires_in: Option<u64>) -> TokenEndpointAnswer {
    TokenEndpointAnswer::Issued(IssuedAccessToken {
        access_token: token.into(),
        expires_in: expires_in.map(Duration::from_secs),
        requested_at: Instant::now(),
    })
}

fn s2s_jwt(claims: &serde_json::Value) -> String {
    let mut base = serde_json::json!({
        "sub": SUBJECT, "iss": TEST_ISSUER, "exp": now_secs() + 3600, "tenant_id": TENANT,
    });
    base.as_object_mut()
        .unwrap()
        .extend(claims.as_object().unwrap().clone());
    sign_jwt(&base, Some(TEST_KID))
}

fn s2s_plugin(exchanger: Arc<ScriptedExchanger>) -> OidcAuthNPlugin {
    s2s_plugin_with(exchanger, ClaimMapperOptions::default())
}

fn s2s_plugin_with(
    exchanger: Arc<ScriptedExchanger>,
    options: ClaimMapperOptions,
) -> OidcAuthNPlugin {
    OidcAuthNPluginBuilder::new(
        base_jwt_validation_config(),
        test_issuer_trust(),
        TEST_S2S_DEFAULT_SUBJECT_TYPE.to_owned(),
    )
    .claim_mapper_options(options)
    .build(
        Arc::new(StaticJwksProvider::available()),
        exchanger,
        MetricsHarness::new().metrics(),
    )
}

async fn exchange(
    plugin: &OidcAuthNPlugin,
    request: ClientCredentialsRequest,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    AuthNResolverPluginBackend::exchange_client_credentials(
        plugin,
        PlatformSecurityContext::outbound_marker(),
        request,
    )
    .await
}

fn issued(outcome: Result<ClientCredentialsOutcome, CanonicalError>) -> ClientCredentialsResult {
    match outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => result,
        other => panic!("expected Issued, got {other:?}"),
    }
}

fn credentials() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new("svc", "secret")
}

#[tokio::test]
async fn an_issued_token_is_validated_returned_and_reused() {
    let token = s2s_jwt(&serde_json::json!({}));
    let exchanger = ScriptedExchanger::new(vec![Ok(token_answer(token.clone(), Some(600)))]);
    let plugin = s2s_plugin(Arc::clone(&exchanger));

    let first = issued(exchange(&plugin, credentials()).await);
    let second = issued(exchange(&plugin, credentials()).await);

    assert!(
        first.access_token.as_ref().unwrap().expose_secret() == token,
        "the credential is the expected one"
    );
    assert_eq!(
        first.security_context.subject_type.as_deref(),
        Some(TEST_S2S_DEFAULT_SUBJECT_TYPE)
    );
    let expires_at = first.security_context.expires_at.expect("expiry");
    let ten_minutes = UtcDateTime::now() + time::Duration::minutes(10);
    assert!(expires_at <= ten_minutes, "expires_in is earlier than exp");
    assert!(
        max_age(&second.cache) <= Duration::from_secs(300),
        "the cache ttl caps reuse"
    );
    assert_eq!(
        exchanger.calls(),
        1,
        "the second call is served from the cache"
    );
}

#[tokio::test]
async fn the_same_invalid_jwt_is_rejected_inbound_and_internal_when_issued() {
    let bad = sign_jwt(
        &serde_json::json!({ "sub": "not-a-uuid", "iss": TEST_ISSUER, "exp": now_secs() + 3600, "tenant_id": TENANT }),
        Some(TEST_KID),
    );
    let exchanger = ScriptedExchanger::new(vec![Ok(token_answer(bad.clone(), None))]);
    let plugin = s2s_plugin(exchanger);

    assert_eq!(
        rejection(backend_authenticate(&plugin, &bad).await),
        RejectionReason::Invalid
    );
    assert!(matches!(
        exchange(&plugin, credentials()).await,
        Err(CanonicalError::Internal { .. })
    ));
}

#[tokio::test]
async fn a_token_issued_expired_inside_the_leeway_is_internal_and_not_cached() {
    let expired = s2s_jwt(&serde_json::json!({ "exp": now_secs() - 10 }));
    let good = s2s_jwt(&serde_json::json!({}));
    let exchanger = ScriptedExchanger::new(vec![
        Ok(token_answer(expired, None)),
        Ok(token_answer(good.clone(), None)),
    ]);
    let plugin = s2s_plugin(Arc::clone(&exchanger));

    assert!(matches!(
        exchange(&plugin, credentials()).await,
        Err(CanonicalError::Internal { .. })
    ));
    let next = issued(exchange(&plugin, credentials()).await);
    assert!(
        next.access_token.unwrap().expose_secret() == good,
        "the credential is the expected one"
    );
    assert_eq!(exchanger.calls(), 2);
}

#[tokio::test]
async fn an_unrepresentable_exp_is_internal_and_the_next_issuance_succeeds() {
    let far = s2s_jwt(&serde_json::json!({ "exp": 300_000_000_000_u64 }));
    let good = s2s_jwt(&serde_json::json!({}));
    let exchanger = ScriptedExchanger::new(vec![
        Ok(token_answer(far, None)),
        Ok(token_answer(good, None)),
    ]);
    let plugin = s2s_plugin(exchanger);

    assert!(matches!(
        exchange(&plugin, credentials()).await,
        Err(CanonicalError::Internal { .. })
    ));
    issued(exchange(&plugin, credentials()).await);
}

#[tokio::test]
async fn a_nil_identity_is_never_cached_and_the_corrected_one_is_issued() {
    let nil = "00000000-0000-0000-0000-000000000000";
    for claims in [
        serde_json::json!({ "sub": nil }),
        serde_json::json!({ "tenant_id": nil }),
    ] {
        let unusable = s2s_jwt(&claims);
        let good = s2s_jwt(&serde_json::json!({}));
        let exchanger = ScriptedExchanger::new(vec![
            Ok(token_answer(unusable.clone(), Some(600))),
            Ok(token_answer(good.clone(), Some(600))),
        ]);
        let plugin = s2s_plugin(Arc::clone(&exchanger));

        assert!(
            matches!(
                exchange(&plugin, credentials()).await,
                Err(CanonicalError::Internal { .. })
            ),
            "{claims}"
        );
        let next = issued(exchange(&plugin, credentials()).await);

        assert!(
            next.access_token.unwrap().expose_secret() == good,
            "the credential is the expected one"
        );
        assert_eq!(exchanger.calls(), 2, "{claims}: the IdP is asked again");
        assert_eq!(
            rejection(backend_authenticate(&plugin, &unusable).await),
            RejectionReason::Invalid,
            "{claims}: inbound refuses it too"
        );
    }
}

#[tokio::test]
async fn a_token_endpoint_rejection_is_answered_as_rejected() {
    let exchanger = ScriptedExchanger::new(vec![Ok(TokenEndpointAnswer::Rejected(
        RejectionReason::InvalidClient,
    ))]);
    let plugin = s2s_plugin(exchanger);

    let outcome = exchange(&plugin, credentials()).await;

    assert!(matches!(
        outcome,
        Ok(ClientCredentialsOutcome::Rejected(rejection)) if rejection.reason == RejectionReason::InvalidClient
    ));
}

#[tokio::test]
async fn an_unreachable_token_endpoint_is_service_unavailable() {
    let exchanger = ScriptedExchanger::new(vec![Err(AuthNError::IdpUnreachable)]);
    let plugin = s2s_plugin(exchanger);
    assert!(matches!(
        exchange(&plugin, credentials()).await,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
}

#[tokio::test]
async fn first_party_scopes_match_on_both_hops_whatever_was_requested() {
    let options = ClaimMapperOptions {
        required_claims: vec![],
        first_party_clients: vec!["svc".to_owned()],
    };
    let token = s2s_jwt(&serde_json::json!({ "azp": "svc", "scope": "orders.read" }));
    let exchanger = ScriptedExchanger::new(vec![Ok(token_answer(token.clone(), None))]);
    let plugin = s2s_plugin_with(exchanger, options);

    let scoped = credentials().with_scopes(Some(
        authn_resolver_sdk::ScopeSet::new(["orders.read"]).unwrap(),
    ));
    let via_exchange = issued(exchange(&plugin, scoped).await);
    let inbound = authenticated(backend_authenticate(&plugin, &token).await);

    assert_eq!(
        via_exchange.security_context.token_scopes,
        vec!["*".to_owned()]
    );
    assert_eq!(
        inbound.security_context.token_scopes,
        via_exchange.security_context.token_scopes
    );
}

#[tokio::test]
async fn third_party_scopes_come_from_the_validated_token() {
    let token = s2s_jwt(&serde_json::json!({ "azp": "partner", "scope": "orders.read" }));
    let exchanger = ScriptedExchanger::new(vec![Ok(token_answer(token.clone(), None))]);
    let plugin = s2s_plugin(exchanger);

    let via_exchange = issued(exchange(&plugin, credentials()).await);
    let inbound = authenticated(backend_authenticate(&plugin, &token).await);

    assert_eq!(
        via_exchange.security_context.token_scopes,
        vec!["orders.read".to_owned()]
    );
    assert_eq!(
        inbound.security_context.token_scopes,
        via_exchange.security_context.token_scopes
    );
}

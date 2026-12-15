//! Authentication orchestrator: JWT-only local validation and the S2S
//! client-credentials exchange.
//!
//! ```text
//! authenticate(token)
//!   ├── opaque (non-JWT) -> Rejected(invalid)  [no network]
//!   └── JWT              -> JwtValidator (local, cached JWKS)
//!                           -> Authenticated, MaxAge = min(result ttl, exp − start)
//! exchange(credentials)
//!   └── S2S token cache -> token endpoint -> JwtValidator -> S2S claim mapper
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use authn_resolver_sdk::client_id::LoggedClientId;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthNResolverPluginSpecV1, AuthenticationOutcome,
    AuthenticationRequest, AuthenticationResult, CachePolicy, ClientCredentialsOutcome,
    ClientCredentialsRequest, ClientCredentialsResult, Rejection, WireSecurityContext,
};
use secrecy::ExposeSecret as _;
use time::UtcDateTime;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::PlatformSecurityContext;
use tracing::{debug, error, instrument, warn};

use crate::config::{
    INSTANCE_SUFFIX, IssuerTrustConfig, JwtValidationConfig, MAX_AUTHENTICATE_RESULT_CACHE_TTL,
};
use crate::domain::claim_mapper::{
    ClaimMapperConfig, ClaimMapperOptions, Claims, default_config as default_claim_mapper_config,
};
use crate::domain::error::AuthNError;
use crate::domain::metrics::AuthNMetrics;
use crate::domain::ports::{ClientCredentialsExchanger, JwksProvider, TokenEndpointAnswer};
use crate::domain::s2s_cache::{CacheKey, CallKind, Issued, Loaded, S2sTokenCache};
use crate::domain::token_type::{TokenType, detect_token_type};
use crate::domain::validator::{JwtClaims, JwtValidator};

/// Default reuse of an eligible bearer verdict (`jwt.authenticate_result_cache_ttl`).
pub const DEFAULT_AUTHENTICATE_RESULT_CACHE_TTL: Duration = Duration::from_secs(30);

/// Default S2S token cache: `s2s_oauth.token_cache.ttl` and `max_entries`.
const DEFAULT_S2S_TOKEN_CACHE_TTL: Duration = Duration::from_secs(300);
const DEFAULT_S2S_TOKEN_CACHE_MAX_ENTRIES: usize = 100;

/// Plugin authentication orchestrator (JWT-only).
///
/// Debug output intentionally omits the validator internals and only shows
/// operational state (registration status and issuer-trust summary).
#[domain_model]
pub struct OidcAuthNPlugin {
    jwt: Arc<JwtCheck>,
    claim_mapper_config: ClaimMapperConfig,
    claim_mapper_options: ClaimMapperOptions,
    /// Caller reuse allowed for bearer-token results; zero means no-store.
    authenticate_result_cache_ttl: Duration,
    /// Injected metrics handle shared across all plugin components.
    metrics: Arc<AuthNMetrics>,
    s2s: Arc<S2sIssuer>,
    s2s_cache: S2sTokenCache,
    is_registered: AtomicBool,
}

impl std::fmt::Debug for OidcAuthNPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcAuthNPlugin")
            .field("is_registered", &self.is_registered())
            .field("issuer_trust", &self.jwt.issuer_trust)
            .finish_non_exhaustive()
    }
}

/// JWT validation shared by the inbound and S2S paths.
struct JwtCheck {
    jwt_validator: JwtValidator,
    jwt_config: JwtValidationConfig,
    /// Runtime issuer trust config (compiled regexes in regex mode, `HashSet` in exact mode).
    issuer_trust: IssuerTrustConfig,
}

impl JwtCheck {
    #[instrument(skip_all, fields(token_type = tracing::field::Empty))]
    async fn validate(&self, token: &str) -> Result<JwtClaims, AuthNError> {
        let token_type = detect_token_type(token);
        tracing::Span::current().record("token_type", tracing::field::debug(&token_type));
        // JWT-only policy: opaque tokens are always rejected fail-closed.
        if matches!(token_type, TokenType::Opaque) {
            debug!("Opaque token detected - rejected (JWT-only policy)");
            return Err(AuthNError::UnsupportedTokenFormat);
        }
        self.jwt_validator
            .validate(token, &self.jwt_config, &self.issuer_trust)
            .await
    }
}

/// Issues S2S tokens: one token endpoint call, then validation and mapping.
struct S2sIssuer {
    jwt: Arc<JwtCheck>,
    token_exchanger: Arc<dyn ClientCredentialsExchanger>,
    claim_mapper_config: ClaimMapperConfig,
    claim_mapper_options: ClaimMapperOptions,
    default_subject_type: String,
    metrics: Arc<AuthNMetrics>,
}

/// Builder for [`OidcAuthNPlugin`] runtime wiring.
#[domain_model]
pub struct OidcAuthNPluginBuilder {
    jwt_config: JwtValidationConfig,
    issuer_trust: IssuerTrustConfig,
    claim_mapper_config: ClaimMapperConfig,
    s2s_claim_mapper_config: ClaimMapperConfig,
    claim_mapper_options: ClaimMapperOptions,
    s2s_default_subject_type: String,
    authenticate_result_cache_ttl: Duration,
    s2s_token_cache_ttl: Duration,
    s2s_token_cache_max_entries: usize,
}

impl OidcAuthNPluginBuilder {
    /// Start a plugin builder with production defaults for optional runtime settings.
    #[must_use]
    pub fn new(
        jwt_config: JwtValidationConfig,
        issuer_trust: IssuerTrustConfig,
        s2s_default_subject_type: String,
    ) -> Self {
        Self {
            jwt_config,
            issuer_trust,
            claim_mapper_config: default_claim_mapper_config(),
            s2s_claim_mapper_config: default_claim_mapper_config(),
            claim_mapper_options: ClaimMapperOptions::default(),
            s2s_default_subject_type,
            authenticate_result_cache_ttl: DEFAULT_AUTHENTICATE_RESULT_CACHE_TTL,
            s2s_token_cache_ttl: DEFAULT_S2S_TOKEN_CACHE_TTL,
            s2s_token_cache_max_entries: DEFAULT_S2S_TOKEN_CACHE_MAX_ENTRIES,
        }
    }

    /// Set the claim mapper used for bearer-token authentication.
    #[must_use]
    pub fn claim_mapper_config(mut self, config: ClaimMapperConfig) -> Self {
        self.claim_mapper_config = config;
        self
    }

    /// Set the same claim mapper for bearer-token and S2S authentication.
    #[must_use]
    pub fn shared_claim_mapper_config(mut self, config: ClaimMapperConfig) -> Self {
        self.claim_mapper_config = config.clone();
        self.s2s_claim_mapper_config = config;
        self
    }

    /// Set the claim mapper used for S2S client-credentials tokens.
    #[must_use]
    pub fn s2s_claim_mapper_config(mut self, config: ClaimMapperConfig) -> Self {
        self.s2s_claim_mapper_config = config;
        self
    }

    /// Set the claim options shared by bearer-token and S2S authentication.
    #[must_use]
    pub fn claim_mapper_options(mut self, options: ClaimMapperOptions) -> Self {
        self.claim_mapper_options = options;
        self
    }

    /// Reuse validation until `ttl` from validation start or JWT `exp`, whichever
    /// comes first. Zero disables reuse. Clamp to [`MAX_AUTHENTICATE_RESULT_CACHE_TTL`]
    /// (300s). File configuration rejects larger values.
    #[must_use]
    pub fn authenticate_result_cache_ttl(mut self, ttl: Duration) -> Self {
        self.authenticate_result_cache_ttl = ttl.min(MAX_AUTHENTICATE_RESULT_CACHE_TTL);
        self
    }

    /// Size the S2S token cache: keep each validated token at most `ttl`
    /// (zero stores nothing) and at most `max_entries` credential keys.
    #[must_use]
    pub fn s2s_token_cache(mut self, ttl: Duration, max_entries: usize) -> Self {
        self.s2s_token_cache_ttl = ttl;
        self.s2s_token_cache_max_entries = max_entries;
        self
    }

    /// Build a plugin instance.
    ///
    /// Metrics registration is performed in the gear's `init()` hook, which always
    /// runs before plugin construction; building the plugin does not register metrics itself.
    #[must_use]
    pub fn build(
        self,
        jwks_provider: Arc<dyn JwksProvider>,
        token_exchanger: Arc<dyn ClientCredentialsExchanger>,
        metrics: Arc<AuthNMetrics>,
    ) -> OidcAuthNPlugin {
        let jwt = Arc::new(JwtCheck {
            jwt_validator: JwtValidator::new(jwks_provider, Arc::clone(&metrics)),
            jwt_config: self.jwt_config,
            issuer_trust: self.issuer_trust,
        });
        let s2s = Arc::new(S2sIssuer {
            jwt: Arc::clone(&jwt),
            token_exchanger,
            claim_mapper_config: self.s2s_claim_mapper_config,
            claim_mapper_options: self.claim_mapper_options.clone(),
            default_subject_type: self.s2s_default_subject_type,
            metrics: Arc::clone(&metrics),
        });
        OidcAuthNPlugin {
            jwt,
            claim_mapper_config: self.claim_mapper_config,
            claim_mapper_options: self.claim_mapper_options,
            authenticate_result_cache_ttl: self.authenticate_result_cache_ttl,
            metrics,
            s2s,
            s2s_cache: S2sTokenCache::new(
                self.s2s_token_cache_ttl,
                self.s2s_token_cache_max_entries,
            ),
            is_registered: AtomicBool::new(false),
        }
    }

    /// Build and register the plugin after `ClientHub` is available.
    ///
    /// This ensures registration happens eagerly at startup instead of lazily
    /// on first authentication request.
    ///
    /// # Errors
    ///
    /// Returns an error if plugin registration fails.
    pub fn build_registered(
        self,
        hub: &ClientHub,
        jwks_provider: Arc<dyn JwksProvider>,
        token_exchanger: Arc<dyn ClientCredentialsExchanger>,
        metrics: Arc<AuthNMetrics>,
    ) -> anyhow::Result<Arc<OidcAuthNPlugin>> {
        let plugin = Arc::new(self.build(jwks_provider, token_exchanger, metrics));
        plugin.register(hub)?;
        Ok(plugin)
    }
}

impl OidcAuthNPlugin {
    /// Register this plugin instance in `ClientHub` under the canonical
    /// AuthN-resolver GTS instance-id scope.
    ///
    /// Registration is guarded to prevent duplicate registration of the same plugin
    /// instance. Calling this method twice on the same `Arc<Self>` returns an error.
    ///
    /// # Errors
    ///
    /// Returns an error if the plugin is already registered.
    pub fn register(self: &Arc<Self>, hub: &ClientHub) -> anyhow::Result<ClientScope> {
        if self.is_registered.swap(true, Ordering::AcqRel) {
            anyhow::bail!("oidc plugin instance is already registered");
        }

        // Convert this concrete plugin into the trait object required by the resolver.
        let client: Arc<dyn AuthNResolverPluginBackend> = self.clone();
        // AuthN resolver resolves plugins by GTS instance id and then loads the
        // scoped client by that same id. Keep this scoped registration in sync
        // with gear-level GTS instance metadata.
        let scope = Self::register_instance_client_scope(hub, client);
        Ok(scope)
    }

    /// Return whether this plugin instance was already registered.
    #[must_use]
    pub fn is_registered(&self) -> bool {
        self.is_registered.load(Ordering::Acquire)
    }

    /// Register plugin under the canonical GTS instance-id scope used by
    /// `authn-resolver` runtime service lookup.
    fn register_instance_client_scope(
        hub: &ClientHub,
        client: Arc<dyn AuthNResolverPluginBackend>,
    ) -> ClientScope {
        let instance_id = AuthNResolverPluginSpecV1::gts_make_instance_id(INSTANCE_SUFFIX);
        let scope = ClientScope::gts_id(instance_id.as_ref());
        hub.register_scoped::<dyn AuthNResolverPluginBackend>(scope.clone(), client);
        scope
    }

    /// Validate a bearer token (JWT-only; opaque tokens are refused).
    ///
    /// **Note:** request-level metrics are recorded by the
    /// [`AuthNResolverPluginBackend`] implementation, which is the production
    /// entry point.
    ///
    /// # Errors
    ///
    /// Returns [`AuthNError`] on validation failure (opaque token, expired,
    /// untrusted issuer, bad signature, etc.).
    pub async fn authenticate(&self, token: &str) -> Result<JwtClaims, AuthNError> {
        self.jwt.validate(token).await
    }

    /// Answer `authenticate` for a presented bearer token.
    async fn authenticate_bearer(
        &self,
        bearer_token: &str,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        let start = Instant::now();
        match self.inbound(bearer_token).await {
            Ok(result) => {
                self.metrics
                    .record_request_success_duration(start.elapsed());
                Ok(AuthenticationOutcome::Authenticated(result))
            }
            Err(error) => {
                let label = error.metric_label();
                self.metrics.increment_error(label);
                self.metrics.increment_request_failure(label);
                // Other failures can change as keys rotate or a token becomes
                // valid. Decide before mapping them to the same wire reason.
                let cache = match error {
                    AuthNError::TokenExpired | AuthNError::UnsupportedTokenFormat => {
                        remaining_policy(self.authenticate_result_cache_ttl, start.elapsed(), None)
                    }
                    _ => CachePolicy::NoStore,
                };
                let rejection = Rejection::new(error.inbound()?).with_cache(cache);
                Ok(AuthenticationOutcome::Rejected(rejection))
            }
        }
    }

    async fn inbound(&self, bearer_token: &str) -> Result<AuthenticationResult, AuthNError> {
        // Reuse is counted from the start, on the monotonic clock: slow
        // validation or a wall-clock correction must not extend it.
        let validation_started = Instant::now();
        let jwt_claims = self.jwt.validate(bearer_token).await?;
        let expires_at = jwt_expiry(jwt_claims.exp)?;
        // The clock-skew leeway lets a token just past `exp` validate; it is
        // still expired, and is neither authenticated nor reusable.
        if expires_at <= UtcDateTime::now() {
            return Err(AuthNError::TokenExpired);
        }

        let claims = jwt_claims_to_map(jwt_claims);
        let security_context = crate::domain::claim_mapper::map_with_bearer_with_options(
            &claims,
            &self.claim_mapper_config,
            &self.claim_mapper_options,
            None,
            &self.metrics,
        )?;

        // Decided after mapping: a token that expired meanwhile is not
        // authenticated.
        let cache = authenticate_cache_policy(
            self.authenticate_result_cache_ttl,
            validation_started.elapsed(),
            expires_at,
            UtcDateTime::now(),
        )?;

        #[cfg(feature = "e2e-diagnostics")]
        tracing::info!(
            marker = "E2E_AUTHN_RESULT",
            subject_id = %security_context.subject_id(),
            subject_tenant_id = %security_context.subject_tenant_id(),
            subject_type = ?security_context.subject_type(),
            token_scopes = ?security_context.token_scopes(),
            "authentication completed"
        );
        Ok(AuthenticationResult::new(
            WireSecurityContext::from_security_context(&security_context)
                .with_expires_at(expires_at),
            cache,
        ))
    }

    /// Answer a client-credentials exchange through the S2S token cache.
    #[instrument(skip_all, fields(client_id = %LoggedClientId(&request.client_id)))]
    async fn exchange(
        &self,
        request: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        let start = Instant::now();
        self.metrics.increment_s2s_exchange();
        if request.scopes.is_some()
            && self
                .s2s
                .claim_mapper_options
                .first_party_clients
                .iter()
                .any(|client| client == &request.client_id)
        {
            warn!(
                "first-party S2S tokens carry every scope; the requested scopes do not narrow them"
            );
        }

        let issuer = Arc::clone(&self.s2s);
        let key = CacheKey::of(&request);
        let outcome = self
            .s2s_cache
            .get(key, CallKind::of(&request), || {
                let owned = request.clone();
                async move { issuer.issue(&owned).await }
            })
            .await;
        self.metrics.record_s2s_exchange_duration(start.elapsed());
        outcome
    }
}

impl S2sIssuer {
    /// One issuance: the token endpoint call, then validation and mapping of
    /// the issued token. Only a token that passes both is answered as issued.
    async fn issue(&self, request: &ClientCredentialsRequest) -> Result<Loaded, CanonicalError> {
        self.try_issue(request).await.map_err(|error| {
            let label = error.metric_label();
            self.metrics.increment_error(label);
            self.metrics.increment_s2s_exchange_error(label);
            error.exchange()
        })
    }

    async fn try_issue(&self, request: &ClientCredentialsRequest) -> Result<Loaded, AuthNError> {
        let issued = match self
            .token_exchanger
            .exchange(request, &self.jwt.issuer_trust)
            .await?
        {
            TokenEndpointAnswer::Issued(issued) => issued,
            TokenEndpointAnswer::Rejected(reason) => return Ok(Loaded::Rejected(reason)),
        };

        let jwt_claims = self
            .jwt
            .validate(issued.access_token.expose_secret())
            .await?;
        let jwt_expires_at = jwt_expiry(jwt_claims.exp)?;

        // Mapped with the S2S mapper; first-party ratio tracking is skipped
        // so service-account tokens do not skew the interactive-user gauge.
        let claims = jwt_claims_to_map(jwt_claims);
        let security_context = crate::domain::claim_mapper::map_with_bearer_opts(
            &claims,
            &self.claim_mapper_config,
            &self.claim_mapper_options,
            None,
            &self.metrics,
            false,
            Some(self.default_subject_type.as_str()),
        )?;

        // Decided after mapping, so a token expiring meanwhile is caught.
        // One monotonic reading for both the remaining validity and its
        // absolute end.
        let validated = tokio::time::Instant::now();
        let (expires_at, valid_for) = exchange_lifetime(
            jwt_expires_at,
            issued.expires_in,
            issued.requested_at,
            validated.into_std(),
            UtcDateTime::now(),
        )?;
        let result = ClientCredentialsResult::new(
            WireSecurityContext::from_security_context(&security_context)
                .with_expires_at(expires_at),
            CachePolicy::NoStore,
        )
        .with_access_token(issued.access_token);
        Ok(Loaded::Issued(Issued {
            result,
            valid_until: validated + valid_for,
        }))
    }
}

#[async_trait]
impl AuthNResolverPluginBackend for OidcAuthNPlugin {
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        // Validated on every call: a local JWT check is cheap. `fresh` needs
        // no handling here.
        self.authenticate_bearer(req.bearer_token.expose_secret())
            .await
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.exchange(req).await
    }
}

/// The JWT `exp` as a time with an RFC 3339 form.
fn jwt_expiry(exp: u64) -> Result<UtcDateTime, AuthNError> {
    i64::try_from(exp)
        .ok()
        .and_then(|exp| UtcDateTime::from_unix_timestamp(exp).ok())
        .filter(|exp| toolkit_security::rfc3339::is_representable(*exp))
        .ok_or(AuthNError::UnrepresentableExpiry)
}

/// The remaining time from `now` to `until`, if positive.
fn remaining(until: UtcDateTime, now: UtcDateTime) -> Option<Duration> {
    Duration::try_from(until - now)
        .ok()
        .filter(|remaining| !remaining.is_zero())
}

/// Subtract monotonic validation time from `ttl` and cap reuse at JWT `exp`.
/// An exhausted TTL yields `NoStore`.
///
/// # Errors
///
/// `TokenExpired` if the JWT has expired at `now`.
fn authenticate_cache_policy(
    ttl: Duration,
    elapsed: Duration,
    expires_at: UtcDateTime,
    now: UtcDateTime,
) -> Result<CachePolicy, AuthNError> {
    let to_exp = remaining(expires_at, now).ok_or(AuthNError::TokenExpired)?;
    Ok(remaining_policy(ttl, elapsed, Some(to_exp)))
}

fn remaining_policy(ttl: Duration, elapsed: Duration, limit: Option<Duration>) -> CachePolicy {
    let left = ttl.saturating_sub(elapsed);
    if left.is_zero() {
        CachePolicy::NoStore
    } else {
        CachePolicy::MaxAge(limit.map_or(left, |cap| cap.min(left)))
    }
}

/// Use the earlier of JWT `exp` and OAuth `expires_in` from request start.
/// Reject tokens already expired, even within clock-skew leeway.
fn exchange_lifetime(
    jwt_expires_at: UtcDateTime,
    expires_in: Option<Duration>,
    requested_at: Instant,
    now: Instant,
    wall: UtcDateTime,
) -> Result<(UtcDateTime, Duration), AuthNError> {
    let jwt_left = remaining(jwt_expires_at, wall).ok_or(AuthNError::TokenExpired)?;
    let Some(expires_in) = expires_in else {
        return Ok((jwt_expires_at, jwt_left));
    };
    let oauth_left = expires_in
        .checked_sub(now.saturating_duration_since(requested_at))
        .filter(|left| !left.is_zero())
        .ok_or(AuthNError::TokenExpired)?;
    if oauth_left >= jwt_left {
        return Ok((jwt_expires_at, jwt_left));
    }
    let oauth_expires_at = time::Duration::try_from(oauth_left)
        .ok()
        .and_then(|left| wall.checked_add(left))
        .map_or(jwt_expires_at, |at| at.min(jwt_expires_at));
    Ok((oauth_expires_at, oauth_left))
}

/// Convert typed JWT claims into a generic claims map for the claim mapper.
///
/// Delegates to serde serialization so that new fields added to [`JwtClaims`]
/// are automatically included.  `Option` fields annotated with
/// `#[serde(skip_serializing_if = "Option::is_none")]` are omitted when `None`.
fn jwt_claims_to_map(jwt_claims: JwtClaims) -> Claims {
    match serde_json::to_value(jwt_claims) {
        Ok(serde_json::Value::Object(map)) => map,
        other => {
            error!(
                result = ?other,
                "JwtClaims serialization produced unexpected result"
            );
            serde_json::Map::new()
        }
    }
}

#[cfg(test)]
#[path = "authenticate_tests.rs"]
mod authenticate_tests;

//! The token manager: mints a worker (`client_credentials`) or user (password) token
//! from the rendered `auth.json`, caches one per identity, and never writes a secret
//! value or a token into a message, a log line or `Debug` output.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use toolkit_http::{HttpClientBuilder, HttpError};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::phase::PhaseSpec;

/// Everything a mint can fail with. Every message names a variable, a tenant, a user, a
/// status or a transport failure; none carries a secret value or a token.
#[derive(Debug)]
pub enum TokenError {
    /// The auth document or its environment is incomplete or wrong.
    Config(String),
    /// The token endpoint could not be reached, or its client could not be built.
    Transport(String),
    /// The token endpoint answered with a non-success status.
    Status(u16),
    /// The token response is not what the grant asks for.
    Response(String),
    /// The document names no worker for this tenant.
    UnknownTenant(Uuid),
    /// The document names no user for this tenant and username.
    UnknownUser { tenant: Uuid, username: String },
    /// There is no tenant to mint a token for.
    NoTenant,
    /// The bearer context could not be built.
    Context(String),
}

impl TokenError {
    /// The credential variable `name` holds nothing to authenticate with.
    fn missing_credential(name: &str) -> Self {
        Self::Config(format!("environment variable {name} is not set or empty"))
    }
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(message) | Self::Transport(message) | Self::Response(message) => {
                f.write_str(message)
            }
            Self::Status(status) => write!(f, "the token endpoint answered with status {status}"),
            Self::UnknownTenant(tenant) => {
                write!(f, "tenant {tenant} is not in the auth document")
            }
            Self::UnknownUser { tenant, username } => write!(
                f,
                "user {username} of tenant {tenant} is not in the auth document"
            ),
            Self::NoTenant => f.write_str("there is no tenant to mint a token for"),
            Self::Context(message) => write!(f, "security context: {message}"),
        }
    }
}

impl std::error::Error for TokenError {}

/// The token endpoint over `toolkit-http`; the only seam the manager has into the network.
#[async_trait::async_trait]
pub(crate) trait GrantTransport: Send + Sync {
    /// Sends `fields` as an `application/x-www-form-urlencoded` body to `url`, trusting the
    /// certificates in `ca_pem`, and returns the status and body text.
    ///
    /// # Errors
    ///
    /// A transport failure: the client could not be built, the request could not be sent, or
    /// the body could not be read.
    async fn post_form(
        &self,
        url: &str,
        fields: &[(&str, &str)],
        ca_pem: &[u8],
    ) -> Result<(u16, String), TokenError>;
}

/// The production transport: one client per grant, trusting the `IdP` CA.
pub(crate) struct ToolkitHttpTransport;

#[async_trait::async_trait]
impl GrantTransport for ToolkitHttpTransport {
    async fn post_form(
        &self,
        url: &str,
        fields: &[(&str, &str)],
        ca_pem: &[u8],
    ) -> Result<(u16, String), TokenError> {
        let builder = HttpClientBuilder::new()
            .add_root_certificates_pem(ca_pem)
            .map_err(|error| transport_error(&error))?;
        let client = builder.build().map_err(|error| transport_error(&error))?;
        let response = client
            .post(url)
            .form(fields)
            .map_err(|error| transport_error(&error))?
            .send()
            .await
            .map_err(|error| transport_error(&error))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|error| transport_error(&error))?;
        Ok((status, body))
    }
}

/// A transport failure, without the response body (which may echo a credential).
fn transport_error(err: &HttpError) -> TokenError {
    TokenError::Transport(err.to_string())
}

/// One worker client in the auth document.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerLogin {
    tenant: Uuid,
    client_id: String,
    secret_env: String,
}

/// One user login in the auth document.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserLogin {
    tenant: Uuid,
    username: String,
    password_env: String,
}

/// A user the loadgen binds a producer or a consumer group to: tenant and login name.
#[derive(Debug, Clone)]
pub(crate) struct UserBinding {
    /// The tenant the bound identity belongs to.
    pub(crate) tenant: Uuid,
    /// The login name the bound identity authenticates as.
    pub(crate) username: String,
}

/// The rendered `auth.json`: the endpoint, audience, CLI client and every identity, with
/// variable names instead of credentials. It holds no secret value and no token.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthDocument {
    token_endpoint: String,
    audience: String,
    user_client_id: String,
    workers: Vec<WorkerLogin>,
    users: Vec<UserLogin>,
}

impl AuthDocument {
    fn worker(&self, tenant: Uuid) -> Option<&WorkerLogin> {
        self.workers.iter().find(|worker| worker.tenant == tenant)
    }

    fn user(&self, tenant: Uuid, username: &str) -> Option<&UserLogin> {
        self.users
            .iter()
            .find(|user| user.tenant == tenant && user.username == username)
    }

    fn declared_env_names(&self) -> impl Iterator<Item = &str> {
        self.workers
            .iter()
            .map(|worker| worker.secret_env.as_str())
            .chain(self.users.iter().map(|user| user.password_env.as_str()))
    }

    /// Refuses a document the manager cannot mint from: no worker, a non-`https`
    /// endpoint or two workers for one tenant.
    fn validate(&self) -> Result<(), TokenError> {
        if self.workers.is_empty() {
            return Err(TokenError::Config(
                "the auth document names no workers".to_owned(),
            ));
        }
        if !self.token_endpoint.starts_with("https://") {
            return Err(TokenError::Config(format!(
                "the token endpoint {} is not https",
                self.token_endpoint
            )));
        }
        let mut seen = HashSet::new();
        for worker in &self.workers {
            if !seen.insert(worker.tenant) {
                return Err(TokenError::Config(format!(
                    "duplicate worker tenant {} in the auth document",
                    worker.tenant
                )));
            }
        }
        Ok(())
    }
}

/// The identity a cached token belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Identity {
    Worker(Uuid),
    User { tenant: Uuid, username: String },
}

impl Identity {
    fn tenant(&self) -> Uuid {
        match self {
            Self::Worker(tenant) | Self::User { tenant, .. } => *tenant,
        }
    }
}

/// A cached token and the window it is good for.
#[derive(Debug)]
struct Cached {
    token: SecretString,
    issued_at_ns: u64,
    lifetime_ns: u64,
}

struct Inner {
    doc: AuthDocument,
    /// Every declared env name resolved to its value at construction.
    secrets: HashMap<String, String>,
    ca_pem: Vec<u8>,
    transport: Arc<dyn GrantTransport>,
    cache: Mutex<HashMap<Identity, Cached>>,
    now_ns: Box<dyn Fn() -> u64 + Send + Sync>,
}

/// Mints and caches the worker and user tokens of one run. `Clone` shares the cache; `Debug`
/// never prints a token or a secret.
#[derive(Clone)]
pub struct TokenManager {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for TokenManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let cached = self
            .inner
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("TokenManager")
            .field("workers", &self.inner.doc.workers.len())
            .field("users", &self.inner.doc.users.len())
            .field("cached", &cached)
            .finish_non_exhaustive()
    }
}

impl TokenManager {
    /// Builds the manager from the parsed auth document, resolving every declared env name and
    /// the `IdP` CA file through `env`.
    ///
    /// # Errors
    ///
    /// [`TokenError::Config`] when the document is invalid, a declared env name is unset or
    /// empty, or `EB_PERF_IDP_CA` is unset or unreadable.
    pub fn from_document(
        doc: AuthDocument,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, TokenError> {
        Self::build(doc, env, Arc::new(ToolkitHttpTransport))
    }

    /// The test constructor: `from_document` with an injected transport and no network.
    ///
    /// # Errors
    ///
    /// As [`TokenManager::from_document`].
    #[cfg(test)]
    pub(crate) fn from_document_with_transport(
        doc: AuthDocument,
        env: &dyn Fn(&str) -> Option<String>,
        transport: Arc<dyn GrantTransport>,
    ) -> Result<Self, TokenError> {
        Self::build(doc, env, transport)
    }

    fn build(
        doc: AuthDocument,
        env: &dyn Fn(&str) -> Option<String>,
        transport: Arc<dyn GrantTransport>,
    ) -> Result<Self, TokenError> {
        doc.validate()?;
        let mut secrets = HashMap::new();
        for name in doc.declared_env_names() {
            let value = env(name)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| TokenError::missing_credential(name))?;
            secrets.insert(name.to_owned(), value);
        }
        let ca_path = env("EB_PERF_IDP_CA").ok_or_else(|| {
            TokenError::Config("environment variable EB_PERF_IDP_CA is not set".to_owned())
        })?;
        let ca_pem = std::fs::read(&ca_path).map_err(|err| {
            TokenError::Config(format!("reading EB_PERF_IDP_CA {ca_path}: {err}"))
        })?;
        Ok(Self {
            inner: Arc::new(Inner {
                doc,
                secrets,
                ca_pem,
                transport,
                cache: Mutex::new(HashMap::new()),
                now_ns: Box::new(crate::clock::now_unix_ns),
            }),
        })
    }

    /// Replaces the clock, so a cache test can cross the half-life without waiting.
    #[cfg(test)]
    pub(crate) fn with_now(mut self, now: Arc<std::sync::atomic::AtomicU64>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.now_ns = Box::new(move || now.load(std::sync::atomic::Ordering::Relaxed));
        }
        self
    }

    /// The worker token of `tenant`.
    ///
    /// # Errors
    ///
    /// [`TokenError::UnknownTenant`] when the document names no worker for `tenant`, and the
    /// errors of the grant.
    pub async fn worker(&self, tenant: Uuid) -> Result<SecretString, TokenError> {
        let login = self
            .inner
            .doc
            .worker(tenant)
            .ok_or(TokenError::UnknownTenant(tenant))?;
        let secret = self.secret(&login.secret_env)?;
        let fields = vec![
            ("grant_type", "client_credentials"),
            ("client_id", login.client_id.as_str()),
            ("client_secret", secret),
            ("audience", self.inner.doc.audience.as_str()),
        ];
        self.cached_or_mint(Identity::Worker(tenant), fields).await
    }

    /// The user token of `tenant` and `username`.
    ///
    /// # Errors
    ///
    /// [`TokenError::UnknownUser`] when the document names no such user, and the errors of the
    /// grant.
    pub async fn user(&self, tenant: Uuid, username: &str) -> Result<SecretString, TokenError> {
        let login = self.doc_user(tenant, username)?;
        let password = self.secret(&login.password_env)?;
        let fields = vec![
            ("grant_type", "password"),
            ("client_id", self.inner.doc.user_client_id.as_str()),
            ("username", login.username.as_str()),
            ("password", password),
            ("audience", self.inner.doc.audience.as_str()),
        ];
        let identity = Identity::User {
            tenant,
            username: login.username.clone(),
        };
        self.cached_or_mint(identity, fields).await
    }

    /// The user producer `producer` of `producers` publishes as.
    ///
    /// # Errors
    ///
    /// [`TokenError::Config`] when the document names no users.
    pub(crate) fn producer_user(
        &self,
        producer: u32,
        producers: u32,
    ) -> Result<UserBinding, TokenError> {
        self.user_at(u64::from(producer), producers)
    }

    /// The user consumer group `group` reads as: the producer it mirrors.
    ///
    /// # Errors
    ///
    /// [`TokenError::Config`] when there is no producer to mirror or the document
    /// names no users.
    pub(crate) fn group_user(&self, group: u32, producers: u32) -> Result<UserBinding, TokenError> {
        if producers == 0 {
            return Err(TokenError::Config(
                "consumers.ownership only_mine needs a producers block".to_owned(),
            ));
        }
        self.user_at(u64::from(group % producers), producers)
    }

    #[expect(
        clippy::integer_division,
        reason = "the slot maps to its share of the pool, not a measurement"
    )]
    fn user_at(&self, slot: u64, slots: u32) -> Result<UserBinding, TokenError> {
        let users = &self.inner.doc.users;
        if users.is_empty() || slots == 0 {
            return Err(TokenError::Config(
                "the auth document names no users".to_owned(),
            ));
        }
        let position =
            usize::try_from(slot * users.len() as u64 / u64::from(slots)).unwrap_or(usize::MAX);
        let login = &users[position.min(users.len() - 1)];
        Ok(UserBinding {
            tenant: login.tenant,
            username: login.username.clone(),
        })
    }

    /// The user's caller context and the subject id its token carries.
    ///
    /// # Errors
    ///
    /// The errors of [`TokenManager::user`] and of [`subject_of_token`].
    pub(crate) async fn user_context(
        &self,
        tenant: Uuid,
        username: &str,
    ) -> Result<(SecurityContext, Uuid), TokenError> {
        let token = self.user(tenant, username).await?;
        let subject = subject_of_token(token.expose_secret())?;
        // The role travels in the bearer; the broker rebuilds the caller from the JWT.
        let context = SecurityContext::builder()
            .subject_id(subject)
            .subject_tenant_id(tenant)
            .bearer_token(token)
            .build()
            .map_err(|err| TokenError::Context(err.to_string()))?;
        Ok((context, subject))
    }

    /// Mints every worker the phase uses and every user its identity class binds, so a
    /// bad identity fails before READY. Producers and consumer groups share the cache.
    ///
    /// # Errors
    ///
    /// The errors of [`TokenManager::worker`] and [`TokenManager::user`].
    pub async fn prime(&self, spec: &PhaseSpec) -> Result<(), TokenError> {
        for tenant in &spec.tenants {
            self.worker(*tenant).await?;
        }
        if let Some(producers) = &spec.producers
            && producers.identity == "user_scoped"
        {
            for producer in 0..producers.count {
                let binding = self.producer_user(producer, producers.count)?;
                self.user(binding.tenant, &binding.username).await?;
            }
        }
        if let Some(consumers) = &spec.consumers
            && consumers.ownership == "only_mine"
        {
            let producers = spec.producers.as_ref().ok_or_else(|| {
                TokenError::Config(
                    "consumers.ownership only_mine needs a producers block".to_owned(),
                )
            })?;
            for group in 0..consumers.groups {
                let binding = self.group_user(group, producers.count)?;
                self.user(binding.tenant, &binding.username).await?;
            }
        }
        Ok(())
    }

    /// Drops every cached token of `tenant`, worker and user alike.
    #[expect(
        clippy::unused_async,
        reason = "it sits on the same async surface as worker and user"
    )]
    pub async fn invalidate(&self, tenant: Uuid) {
        self.inner
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|identity, _| identity.tenant() != tenant);
    }

    fn doc_user(&self, tenant: Uuid, username: &str) -> Result<&UserLogin, TokenError> {
        self.inner
            .doc
            .user(tenant, username)
            .ok_or_else(|| TokenError::UnknownUser {
                tenant,
                username: username.to_owned(),
            })
    }

    fn secret(&self, name: &str) -> Result<&str, TokenError> {
        self.inner
            .secrets
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| TokenError::missing_credential(name))
    }

    async fn cached_or_mint<'a>(
        &'a self,
        identity: Identity,
        fields: Vec<(&'a str, &'a str)>,
    ) -> Result<SecretString, TokenError> {
        let now_ns = (self.inner.now_ns)();
        if let Some(token) = self.fresh(&identity, now_ns) {
            return Ok(token);
        }
        let (status, body) = self
            .inner
            .transport
            .post_form(&self.inner.doc.token_endpoint, &fields, &self.inner.ca_pem)
            .await?;
        if !(200..300).contains(&status) {
            return Err(TokenError::Status(status));
        }
        let (token, lifetime_ns) = parse_token_response(&body)?;
        self.inner
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                identity,
                Cached {
                    token: token.clone(),
                    issued_at_ns: now_ns,
                    lifetime_ns,
                },
            );
        Ok(token)
    }

    /// The cached token of `identity`, while less than half its lifetime has passed.
    #[expect(
        clippy::integer_division,
        reason = "half the lifetime is a coarse refresh threshold, not a measurement"
    )]
    fn fresh(&self, identity: &Identity, now_ns: u64) -> Option<SecretString> {
        let cache = self
            .inner
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cached = cache.get(identity)?;
        if now_ns.saturating_sub(cached.issued_at_ns) < cached.lifetime_ns / 2 {
            Some(cached.token.clone())
        } else {
            None
        }
    }
}

/// Reads the token and its lifetime from a grant response, refusing anything else.
fn parse_token_response(body: &str) -> Result<(SecretString, u64), TokenError> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| TokenError::Response(format!("the token response is not JSON: {err}")))?;
    let token = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| TokenError::Response("the token response has no access_token".to_owned()))?;
    let expires_in = value
        .get("expires_in")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| TokenError::Response("the token response has no expires_in".to_owned()))?;
    Ok((
        SecretString::from(token.to_owned()),
        expires_in.saturating_mul(1_000_000_000),
    ))
}

/// The `sub` of a token the manager minted one call earlier: base64url payload, no
/// signature check, the same reading `runner/preflight.py:133` does.
fn subject_of_token(token: &str) -> Result<Uuid, TokenError> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| TokenError::Response("the token is not a JWT".to_owned()))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .map_err(|_| TokenError::Response("the token payload is not base64url".to_owned()))?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| TokenError::Response("the token payload is not JSON".to_owned()))?;
    let subject = claims
        .get("sub")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| TokenError::Response("the token has no sub".to_owned()))?;
    Uuid::parse_str(subject)
        .map_err(|_| TokenError::Response("the token sub is not a UUID".to_owned()))
}

/// Builds the worker-bearer context of `tenant`.
///
/// # Errors
///
/// The errors of [`TokenManager::worker`] and the context builder.
pub(crate) async fn context_for(
    manager: &TokenManager,
    tenant: Uuid,
) -> Result<SecurityContext, TokenError> {
    let token = manager.worker(tenant).await?;
    SecurityContext::builder()
        .subject_id(tenant)
        .subject_tenant_id(tenant)
        .bearer_token(token)
        .build()
        .map_err(|err| TokenError::Context(err.to_string()))
}

#[cfg(test)]
#[path = "tokens_tests.rs"]
mod tests;

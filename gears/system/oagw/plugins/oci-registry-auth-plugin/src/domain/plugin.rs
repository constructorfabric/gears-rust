//! The auth plugin: one token exchange per request, or a cached token.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use oagw_sdk::plugin::{
    AuthContext, AuthPlugin, ConfigViolation, Credential, CredentialKey, PluginError, QueryChange,
    SigningContext, SigningOutput,
};
use tokio::time::Instant;
use toolkit_macros::domain_model;
use zeroize::Zeroizing;

use super::cache::{CacheKey, TokenCache, usable_for};
use super::endpoint::{ExchangeConfig, PASSWORD, TokenHosts, USERNAME};
use super::scope::token_scope;
use super::{TokenClient, TokenRequest};

/// Authenticates requests to an OCI registry with a token from its token
/// endpoint.
#[domain_model]
pub struct OciRegistryAuth {
    hosts: TokenHosts,
    client: Arc<dyn TokenClient>,
    cache: TokenCache,
}

impl OciRegistryAuth {
    /// A plugin that sends token requests to `hosts` only, through `client`.
    pub fn new(hosts: TokenHosts, client: Arc<dyn TokenClient>, cache: TokenCache) -> Self {
        Self {
            hosts,
            client,
            cache,
        }
    }
}

#[async_trait]
impl AuthPlugin for OciRegistryAuth {
    fn credential_keys(&self) -> &'static [CredentialKey] {
        &[USERNAME, PASSWORD]
    }

    fn validate_config(&self, config: &HashMap<String, String>) -> Result<(), ConfigViolation> {
        ExchangeConfig::parse(config, &self.hosts).map(|_| ())
    }

    /// Nothing: the token depends on the final path, which only the signing
    /// phase sees.
    async fn authenticate(&self, _ctx: &mut AuthContext<'_>) -> Result<(), PluginError> {
        Ok(())
    }

    fn signs(&self) -> bool {
        true
    }

    /// The token does not cover the body, so a layer upload stays streamed.
    fn signs_body(&self, _config: &HashMap<String, String>, _declared_len: Option<u64>) -> bool {
        false
    }

    /// Both secrets are read on every request, also for a cached token: the
    /// caller must still be allowed to read them.
    async fn sign(&self, ctx: &SigningContext<'_>) -> Result<SigningOutput, PluginError> {
        let config = ExchangeConfig::parse(ctx.config(), &self.hosts)
            .map_err(|violation| PluginError::InvalidConfig(violation.detail()))?;
        let scope = token_scope(&ctx.request().method, &ctx.request().path)?;
        let query = without_mount(&ctx.request().method, ctx.request().query.as_deref());
        let (username, password) =
            tokio::try_join!(ctx.credential(USERNAME), ctx.credential(PASSWORD))?;
        let authorization = basic_credentials(&username, &password)?;
        let request = TokenRequest {
            endpoint: &config.endpoint,
            service: config.service,
            scope: scope.as_deref(),
            authorization: &authorization,
        };

        let key = CacheKey::new(ctx.tenant_id(), &request);
        if let Some(token) = self.cache.get(&key) {
            return Ok(bearer(&token).with_query(query));
        }
        let started = Instant::now();
        let issued = self.client.fetch(request).await?;
        if !is_b64token(&issued.token) {
            return Err(PluginError::InvalidTokenResponse(
                "the token is not a bearer token",
            ));
        }
        let output = bearer(&issued.token).with_query(query);
        let ttl = usable_for(issued.lifetime, started.elapsed());
        self.cache.put(key, issued.token, ttl);
        Ok(output)
    }
}

/// Turn a blob mount into a normal upload, the fallback the specification
/// provides. The token has no access to the source repository, and a registry
/// refuses the whole request over it. `POST` only starts uploads. The other
/// parameters stay as they are, byte for byte.
fn without_mount(method: &str, query: Option<&str>) -> QueryChange {
    let Some(query) = query.filter(|_| method == "POST") else {
        return QueryChange::Keep;
    };
    let is_mount = |pair: &&str| {
        url::form_urlencoded::parse(pair.as_bytes())
            .any(|(name, _)| matches!(&*name, "mount" | "from"))
    };
    if !query.split('&').any(|pair| is_mount(&pair)) {
        return QueryChange::Keep;
    }
    let rest: Vec<&str> = query.split('&').filter(|pair| !is_mount(pair)).collect();
    if rest.is_empty() {
        QueryChange::Remove
    } else {
        QueryChange::Replace(rest.join("&"))
    }
}

fn bearer(token: &str) -> SigningOutput {
    SigningOutput::default().with_header("authorization", format!("Bearer {token}"))
}

/// The `Authorization` value of the token request (RFC 7617).
fn basic_credentials(
    username: &Credential,
    password: &Credential,
) -> Result<Zeroizing<String>, PluginError> {
    let username = text(username).ok_or(PluginError::InvalidConfig(
        "the secret under auth.config.username_ref is not UTF-8 or has a control character",
    ))?;
    let password = text(password).ok_or(PluginError::InvalidConfig(
        "the secret under auth.config.password_ref is not UTF-8 or has a control character",
    ))?;
    // The receiver splits at the first colon.
    if username.contains(':') {
        return Err(PluginError::InvalidConfig(
            "the secret under auth.config.username_ref contains ':', which a Basic user name cannot",
        ));
    }
    // Sized up front: growing would leave a copy behind.
    let mut pair = Zeroizing::new(String::with_capacity(username.len() + 1 + password.len()));
    pair.push_str(username);
    pair.push(':');
    pair.push_str(password);
    let encoded = Zeroizing::new(STANDARD.encode(pair.as_bytes()));
    let mut value = Zeroizing::new(String::with_capacity("Basic ".len() + encoded.len()));
    value.push_str("Basic ");
    value.push_str(&encoded);
    Ok(value)
}

/// The secret as text without control characters, which RFC 7617 forbids.
fn text(secret: &Credential) -> Option<&str> {
    std::str::from_utf8(secret.as_bytes())
        .ok()
        .filter(|text| !text.chars().any(char::is_control))
}

/// Whether `token` is an RFC 6750 `b64token`. Nothing else can be sent as a
/// bearer token.
fn is_b64token(token: &str) -> bool {
    let body = token.trim_end_matches('=');
    !body.is_empty()
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "plugin_tests.rs"]
mod tests;

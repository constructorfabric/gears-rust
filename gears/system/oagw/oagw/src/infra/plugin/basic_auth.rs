//! HTTP Basic auth plugin (RFC 7617).

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use credstore_sdk::{CredStoreClientV1, SecretValue};
use zeroize::Zeroizing;

use crate::domain::plugin::basic::{BasicAuthConfig, PASSWORD_REF_FIELD, USERNAME_REF_FIELD};
use crate::domain::plugin::credentials::{PASSWORD_REF_KEY, USERNAME_REF_KEY};
use crate::domain::plugin::{AuthContext, AuthPlugin, PluginError};
use crate::infra::plugin::read_credential;

/// The authentication scheme and the space before the credentials.
const SCHEME: &str = "Basic ";

/// Auth plugin that reads a user name and a password from the credential
/// store and sets `Authorization: Basic base64(username ":" password)`.
pub struct BasicAuthPlugin {
    credstore: Arc<dyn CredStoreClientV1>,
}

impl BasicAuthPlugin {
    /// Create the plugin, resolving secrets through the given credential store.
    #[must_use]
    pub fn new(credstore: Arc<dyn CredStoreClientV1>) -> Self {
        Self { credstore }
    }
}

#[async_trait]
impl AuthPlugin for BasicAuthPlugin {
    /// Both secrets are read concurrently, as the caller and on every
    /// request, so a rotated one is used from the next request. If both
    /// reads fail, the error is the one that fails first (the user name's
    /// when they fail together). Errors name the config key, never the
    /// reference or the value (F0008).
    async fn authenticate(&self, ctx: &mut AuthContext) -> Result<(), PluginError> {
        let config = BasicAuthConfig::parse(Some(&ctx.config)).map_err(|e| {
            PluginError::InvalidConfig(format!("invalid basic auth config: {}", e.detail))
        })?;
        let (username, password) = tokio::try_join!(
            biased;
            read_credential(
                self.credstore.as_ref(),
                &ctx.security_context,
                USERNAME_REF_KEY,
                &config.username_ref,
            ),
            read_credential(
                self.credstore.as_ref(),
                &ctx.security_context,
                PASSWORD_REF_KEY,
                &config.password_ref,
            ),
        )?;
        let value = basic_credentials(&username, &password)?;
        ctx.set_headers.push(("authorization".into(), value));
        Ok(())
    }
}

/// The `Authorization` value for a user name and password (RFC 7617):
/// the UTF-8 octets as stored, without Unicode normalization, in padded
/// standard base64. Either may be empty.
fn basic_credentials(
    username: &SecretValue,
    password: &SecretValue,
) -> Result<String, PluginError> {
    let username = text(username, USERNAME_REF_FIELD)?;
    let password = text(password, PASSWORD_REF_FIELD)?;
    // The receiver splits at the first colon, so one in the user name would
    // move the rest of it into the password.
    if username.contains(':') {
        return Err(PluginError::InvalidConfig(format!(
            "secret referenced by {USERNAME_REF_FIELD} contains ':', which a Basic user name cannot"
        )));
    }
    // Sized up front: growing would leave an unscrubbed copy behind.
    let mut pair = Zeroizing::new(String::with_capacity(username.len() + 1 + password.len()));
    pair.push_str(username);
    pair.push(':');
    pair.push_str(password);
    let encoded = Zeroizing::new(STANDARD.encode(pair.as_bytes()));
    // The proxy moves this string into the outbound header without a copy.
    let mut value = String::with_capacity(SCHEME.len() + encoded.len());
    value.push_str(SCHEME);
    value.push_str(&encoded);
    Ok(value)
}

/// The secret as text: UTF-8 without control characters, which RFC 7617
/// forbids in both parts.
fn text<'a>(secret: &'a SecretValue, field: &str) -> Result<&'a str, PluginError> {
    let text = std::str::from_utf8(secret.as_bytes()).map_err(|_| {
        PluginError::Internal(format!("secret referenced by {field} is not valid UTF-8"))
    })?;
    if text.chars().any(char::is_control) {
        return Err(PluginError::InvalidConfig(format!(
            "secret referenced by {field} contains a control character"
        )));
    }
    Ok(text)
}

#[cfg(test)]
#[path = "basic_auth_unit_tests.rs"]
mod tests;

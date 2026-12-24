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
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use credstore_sdk::CredStoreError;
    use toolkit_security::SecurityContext;
    use uuid::Uuid;

    use super::*;
    use crate::domain::test_support::{ErroringCredStore, MockCredStoreClient};

    fn encode(username: &[u8], password: &[u8]) -> Result<String, PluginError> {
        basic_credentials(
            &SecretValue::new(username.to_vec()),
            &SecretValue::new(password.to_vec()),
        )
    }

    fn auth_ctx(username_ref: &str, password_ref: &str) -> AuthContext {
        AuthContext::new(
            HashMap::from([
                (USERNAME_REF_KEY.into(), username_ref.into()),
                (PASSWORD_REF_KEY.into(), password_ref.into()),
            ]),
            SecurityContext::builder()
                .subject_tenant_id(Uuid::new_v4())
                .subject_id(Uuid::new_v4())
                .build()
                .unwrap(),
        )
    }

    /// The RFC 7617 examples (sections 2 and 2.1), a colon in the password,
    /// the empty halves, padding, and a decomposed `é` that stays as stored.
    #[test]
    fn encodes_as_rfc_7617() {
        for (username, password, expected) in [
            ("Aladdin", "open sesame", "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="),
            ("test", "123\u{a3}", "dGVzdDoxMjPCow=="),
            ("user", "a:b:c", "dXNlcjphOmI6Yw=="),
            ("user", "", "dXNlcjo="),
            ("", "token", "OnRva2Vu"),
            ("", "", "Og=="),
            ("u", "e\u{301}", "dTplzIE="),
            // `+` and `/`: the standard alphabet, not the URL-safe one.
            ("u", "\u{fbff}\u{7fe}", "dTrvr7/fvg=="),
        ] {
            assert_eq!(
                encode(username.as_bytes(), password.as_bytes()).unwrap(),
                format!("Basic {expected}"),
                "{username:?} {password:?}"
            );
        }
    }

    /// A colon in the user name, or a control character in either part, is a
    /// misconfiguration naming the key, not the value.
    #[test]
    fn values_basic_auth_cannot_carry_are_a_misconfiguration() {
        for (username, password, field) in [
            ("hush:hush", "pass", USERNAME_REF_FIELD),
            ("hush\n", "pass", USERNAME_REF_FIELD),
            ("hush\0", "pass", USERNAME_REF_FIELD),
            ("user", "hush\r\nx-injected: 1", PASSWORD_REF_FIELD),
            ("user", "hush\u{7f}", PASSWORD_REF_FIELD),
        ] {
            let err = encode(username.as_bytes(), password.as_bytes()).unwrap_err();
            let PluginError::InvalidConfig(text) = &err else {
                panic!("{username:?} {password:?}: {err:?}");
            };
            assert!(text.contains(field), "{text}");
            assert!(!text.contains("hush"), "{text}");
        }
    }

    #[test]
    fn a_secret_that_is_not_utf8_is_internal() {
        for (username, password, field) in [
            (&b"\xff\xfe"[..], &b"pass"[..], USERNAME_REF_FIELD),
            (&b"user"[..], &b"\xff\xfe"[..], PASSWORD_REF_FIELD),
        ] {
            let err = encode(username, password).unwrap_err();
            assert!(
                matches!(&err, PluginError::Internal(text) if text.contains(field)),
                "{err:?}"
            );
        }
    }

    #[tokio::test]
    async fn sets_only_the_authorization_header() {
        let plugin = BasicAuthPlugin::new(Arc::new(MockCredStoreClient::with_secrets(vec![
            ("legacy-user".into(), "Aladdin".into()),
            ("legacy-pass".into(), "open sesame".into()),
        ])));
        let mut ctx = auth_ctx("cred://legacy-user", "legacy-pass");
        plugin.authenticate(&mut ctx).await.unwrap();
        assert_eq!(
            ctx.set_headers,
            [(
                "authorization".to_owned(),
                "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==".to_owned()
            )]
        );
    }

    /// Store errors follow the one credential mapping, without the reference
    /// or the store's text.
    #[tokio::test]
    async fn credstore_errors_follow_the_credential_mapping_without_the_ref() {
        type MakeError = fn() -> CredStoreError;
        let cases: [(MakeError, &str); 5] = [
            (|| CredStoreError::NotFound, "not found"),
            (|| CredStoreError::AccessDenied, "not found"),
            (
                || CredStoreError::ServiceUnavailable {
                    detail: "some-user: backend down".into(),
                    retry_after: Some(Duration::from_secs(7)),
                },
                "unavailable, 7s",
            ),
            (
                || CredStoreError::Internal("failed reading some-user".into()),
                "unavailable, no hint",
            ),
            (|| CredStoreError::Conflict, "internal"),
        ];
        for (error, expected) in cases {
            let plugin = BasicAuthPlugin::new(Arc::new(ErroringCredStore(error)));
            let mut ctx = auth_ctx("cred://some-user", "cred://some-pass");
            let err = plugin.authenticate(&mut ctx).await.unwrap_err();
            let got = match &err {
                PluginError::SecretNotFound {
                    key: USERNAME_REF_KEY,
                    ..
                } => "not found",
                PluginError::CredentialStoreUnavailable {
                    retry_after: None, ..
                } => "unavailable, no hint",
                PluginError::CredentialStoreUnavailable {
                    retry_after: Some(d),
                    ..
                } if *d == Duration::from_secs(7) => "unavailable, 7s",
                PluginError::Internal(_) => "internal",
                other => panic!("{expected}: unexpected {other:?}"),
            };
            assert_eq!(got, expected, "{err:?}");
            let text = err.to_string();
            assert!(text.contains(USERNAME_REF_FIELD), "{text}");
            assert!(!text.contains("some-"), "{text}");
            assert!(ctx.set_headers.is_empty());
        }
    }

    #[tokio::test]
    async fn a_bad_config_is_a_misconfiguration_without_the_ref() {
        let plugin = BasicAuthPlugin::new(Arc::new(MockCredStoreClient::empty()));
        let mut ctx = auth_ctx("cred://user", "cred://bad ref!");
        let err = plugin.authenticate(&mut ctx).await.unwrap_err();
        let PluginError::InvalidConfig(text) = &err else {
            panic!("expected InvalidConfig, got {err:?}");
        };
        assert!(text.contains(PASSWORD_REF_FIELD), "{text}");
        assert!(!text.contains("bad ref"), "{text}");
    }
}

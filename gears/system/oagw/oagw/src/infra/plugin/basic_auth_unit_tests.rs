//! Unit tests of the HTTP Basic auth plugin.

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

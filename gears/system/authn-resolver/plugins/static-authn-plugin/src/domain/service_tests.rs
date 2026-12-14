// Created: 2026-04-07 by Constructor Tech
use secrecy::{ExposeSecret, SecretString};
use toolkit_security::SecurityContext;

use super::*;
use crate::config::{S2sCredentialMapping, TokenMapping};
use uuid::Uuid;

fn default_config() -> StaticAuthNPluginConfig {
    StaticAuthNPluginConfig::accept_all()
}

/// The context `authenticate(token)` yields, as a consumer builds it.
fn authenticated(service: &Service, token: &str) -> SecurityContext {
    match service.authenticate(token) {
        AuthenticationOutcome::Authenticated(result) => {
            assert_eq!(result.cache, CachePolicy::NoStore);
            assert!(result.security_context.expires_at.is_none());
            assert!(result.access_token.is_none());
            result
                .security_context(&SecretString::from(token.to_owned()))
                .unwrap()
        }
        other => panic!("expected Authenticated, got {other:?}"),
    }
}

fn assert_rejected(outcome: &AuthenticationOutcome) {
    assert!(
        matches!(
            outcome,
            AuthenticationOutcome::Rejected(Rejection {
                reason: RejectionReason::Invalid,
                ..
            })
        ),
        "{outcome:?}"
    );
}

fn issued(service: &Service, request: &ClientCredentialsRequest) -> ClientCredentialsResult {
    match service.exchange_client_credentials(request) {
        ClientCredentialsOutcome::Issued(result) => {
            assert_eq!(result.cache, CachePolicy::NoStore);
            result
        }
        other => panic!("expected Issued, got {other:?}"),
    }
}

fn assert_invalid_client(outcome: &ClientCredentialsOutcome) {
    assert!(
        matches!(
            outcome,
            ClientCredentialsOutcome::Rejected(Rejection {
                reason: RejectionReason::InvalidClient,
                ..
            })
        ),
        "{outcome:?}"
    );
}

#[test]
fn accept_all_mode_returns_default_identity() {
    let service = Service::from_config(&default_config());
    let ctx = authenticated(&service, "any-token-value");
    assert_eq!(
        ctx.subject_id(),
        toolkit_security::constants::DEFAULT_SUBJECT_ID
    );
    assert_eq!(
        ctx.subject_tenant_id(),
        toolkit_security::constants::DEFAULT_TENANT_ID
    );
    assert_eq!(ctx.token_scopes(), &["*"]);
    assert!(
        ctx.bearer_token().map(ExposeSecret::expose_secret) == Some("any-token-value"),
        "the credential is the expected one"
    );
}

#[test]
fn accept_all_mode_rejects_empty_token() {
    let service = Service::from_config(&default_config());
    assert_rejected(&service.authenticate(""));
}

#[test]
fn static_tokens_mode_returns_mapped_identity() {
    let user_a_id = Uuid::parse_str("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa").unwrap();
    let tenant_a = Uuid::parse_str("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb").unwrap();

    let cfg = StaticAuthNPluginConfig {
        mode: AuthNMode::StaticTokens,
        tokens: vec![TokenMapping {
            token: SecretString::from("token-user-a"),
            identity: IdentityConfig {
                subject_id: user_a_id,
                subject_tenant_id: tenant_a,
                token_scopes: vec!["read:data".to_owned()],
                subject_type: None,
            },
        }],
        ..default_config()
    };

    // Redaction proof: the raw token must not appear in Debug output.
    let mapping_debug = format!("{:?}", cfg.tokens[0]);
    assert!(!mapping_debug.contains("token-user-a"));

    let service = Service::from_config(&cfg);
    let ctx = authenticated(&service, "token-user-a");
    assert_eq!(ctx.subject_id(), user_a_id);
    assert_eq!(ctx.subject_tenant_id(), tenant_a);
    assert_eq!(ctx.token_scopes(), &["read:data"]);
    assert!(
        ctx.bearer_token().map(ExposeSecret::expose_secret) == Some("token-user-a"),
        "the credential is the expected one"
    );
}

#[test]
fn static_tokens_mode_rejects_unknown_token() {
    let cfg = StaticAuthNPluginConfig {
        mode: AuthNMode::StaticTokens,
        tokens: vec![TokenMapping {
            token: SecretString::from("known-token"),
            identity: IdentityConfig::default(),
        }],
        ..default_config()
    };
    let service = Service::from_config(&cfg);
    assert_rejected(&service.authenticate("unknown-token"));
}

#[test]
fn static_tokens_mode_rejects_empty_token() {
    let cfg = StaticAuthNPluginConfig {
        mode: AuthNMode::StaticTokens,
        tokens: vec![],
        ..default_config()
    };
    let service = Service::from_config(&cfg);
    assert_rejected(&service.authenticate(""));
}

#[test]
fn subject_type_propagated_in_security_context() {
    let cfg = StaticAuthNPluginConfig {
        default_identity: IdentityConfig {
            subject_type: Some("user".to_owned()),
            ..IdentityConfig::default()
        },
        ..default_config()
    };
    let service = Service::from_config(&cfg);
    assert_eq!(
        authenticated(&service, "any-token").subject_type(),
        Some("user")
    );
}

#[test]
fn subject_type_none_when_not_configured() {
    let service = Service::from_config(&default_config());
    assert_eq!(authenticated(&service, "any-token").subject_type(), None);
}

fn svc_id() -> Uuid {
    Uuid::parse_str("cccccccc-cccc-cccc-cccc-cccccccccccc").unwrap()
}

fn svc_tenant() -> Uuid {
    Uuid::parse_str("dddddddd-dddd-dddd-dddd-dddddddddddd").unwrap()
}

fn s2s_config(bearer_token: Option<&str>) -> StaticAuthNPluginConfig {
    StaticAuthNPluginConfig {
        s2s_credentials: vec![S2sCredentialMapping {
            client_id: "my-service".to_owned(),
            client_secret: SecretString::from("my-secret"),
            identity: IdentityConfig {
                subject_id: svc_id(),
                subject_tenant_id: svc_tenant(),
                token_scopes: vec!["platform.internal".to_owned()],
                subject_type: Some("service".to_owned()),
            },
            bearer_token: bearer_token.map(|t| SecretString::from(t.to_owned())),
        }],
        ..default_config()
    }
}

#[test]
fn test_exchange_s2s_with_bearer_token() {
    let service = Service::from_config(&s2s_config(Some("s2s-issued-token")));
    let request = ClientCredentialsRequest::new("my-service", "my-secret");
    let result = issued(&service, &request);
    assert!(
        result
            .access_token
            .as_ref()
            .map(authn_resolver_sdk::WireSecret::expose_secret)
            == Some("s2s-issued-token"),
        "the credential is the expected one"
    );
    let ctx = result.security_context().unwrap();
    assert_eq!(ctx.subject_id(), svc_id());
    assert_eq!(ctx.subject_tenant_id(), svc_tenant());
    assert_eq!(ctx.token_scopes(), &["platform.internal"]);
    assert_eq!(ctx.subject_type(), Some("service"));
    assert!(
        ctx.bearer_token().map(ExposeSecret::expose_secret) == Some("s2s-issued-token"),
        "the credential is the expected one"
    );
}

#[test]
fn s2s_exchange_returns_identity_for_valid_credentials() {
    let service = Service::from_config(&s2s_config(None));
    let request = ClientCredentialsRequest::new("my-service", "my-secret");
    let result = issued(&service, &request);
    assert!(result.access_token.is_none());
    let ctx = result.security_context().unwrap();
    assert_eq!(ctx.subject_id(), svc_id());
    assert_eq!(ctx.subject_tenant_id(), svc_tenant());
    assert_eq!(ctx.token_scopes(), &["platform.internal"]);
    assert_eq!(ctx.subject_type(), Some("service"));
    // No configured bearer: no token in the SecurityContext.
    assert!(ctx.bearer_token().is_none());
}

#[test]
fn s2s_exchange_rejects_wrong_secret() {
    let service = Service::from_config(&s2s_config(None));
    // `my-secret` is configured: a different length, the same length, a
    // prefix, an extension, and one differing only in its last byte.
    for secret in [
        "wrong",
        "my-secreX",
        "my-secre",
        "my-secret!",
        "my-secreT",
        "",
    ] {
        assert_invalid_client(
            &service
                .exchange_client_credentials(&ClientCredentialsRequest::new("my-service", secret)),
        );
    }
}

#[test]
fn s2s_exchange_rejects_unknown_client_id() {
    let service = Service::from_config(&s2s_config(None));
    assert_invalid_client(
        &service.exchange_client_credentials(&ClientCredentialsRequest::new(
            "unknown-service",
            "my-secret",
        )),
    );
}

#[test]
fn s2s_exchange_is_rejected_with_no_credentials_configured() {
    let service = Service::from_config(&default_config());
    assert_invalid_client(
        &service
            .exchange_client_credentials(&ClientCredentialsRequest::new("any-service", "secret")),
    );
}

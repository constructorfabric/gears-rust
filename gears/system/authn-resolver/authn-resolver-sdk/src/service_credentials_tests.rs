use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use tracing_test::traced_test;
use uuid::Uuid;

use super::*;
use crate::error::RejectionReason;
use crate::models::WireSecurityContext;
use crate::testing::MockAuthNResolver;

const SECRET: &str = "s2s-SENTINEL-5be1";

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(7), Uuid::from_u128(8), vec!["*".to_owned()])
}

fn config() -> ClientCredentialsConfig {
    ClientCredentialsConfig::new("svc", SecretString::from(SECRET.to_owned()))
}

fn credentials(mock: &Arc<MockAuthNResolver>) -> ServiceCredentials {
    ServiceCredentials::new(Arc::clone(mock) as Arc<dyn AuthNResolverApi>, &config()).unwrap()
}

fn context_with_bearer(bearer: &str) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(7))
        .subject_tenant_id(Uuid::from_u128(8))
        .bearer_token(SecretString::from(bearer.to_owned()))
        .build()
        .unwrap()
}

// ---------------------------------------------------------------- config

#[test]
fn config_validation_names_the_field_never_the_value() {
    assert_eq!(
        ClientCredentialsConfig::new("  ", SecretString::from(SECRET.to_owned())).validate(),
        Err(ClientCredentialsConfigError::BlankClientId)
    );
    assert_eq!(
        ClientCredentialsConfig::new("svc", SecretString::from(" \t".to_owned())).validate(),
        Err(ClientCredentialsConfigError::BlankClientSecret)
    );
    assert_eq!(
        ClientCredentialsConfig::default().validate(),
        Err(ClientCredentialsConfigError::BlankClientId)
    );
    let bad_scope = config().with_scopes(["has space"]).validate().unwrap_err();
    assert!(matches!(bad_scope, ClientCredentialsConfigError::Scopes(_)));
    assert!(!bad_scope.to_string().contains("has space"), "{bad_scope}");
    assert!(matches!(
        config().with_scopes(Vec::<String>::new()).validate(),
        Err(ClientCredentialsConfigError::Scopes(_))
    ));
    assert_eq!(config().with_scopes(["read"]).validate(), Ok(()));
    assert_eq!(
        ClientCredentialsConfig::new("svc\nx", SecretString::from(SECRET.to_owned())).validate(),
        Err(ClientCredentialsConfigError::MalformedClientId)
    );
    let malformed = ClientCredentialsConfigError::MalformedClientId.to_string();
    assert!(!malformed.contains("svc"), "{malformed}");
}

#[test]
fn config_parses_the_existing_section_shape_and_never_serializes_the_secret() {
    let cfg: ClientCredentialsConfig = serde_json::from_str(&format!(
        r#"{{"client_id":"svc","client_secret":"{SECRET}"}}"#
    ))
    .unwrap();
    assert_eq!(cfg.client_id, "svc");
    assert!(
        cfg.client_secret.expose_secret() == SECRET,
        "the credential is the expected one"
    );
    assert!(cfg.scopes.is_none());
    let json = serde_json::to_string(&cfg).unwrap();
    assert!(
        !json.contains("SENTINEL"),
        "the serialized form omits the secret"
    );
    assert!(!format!("{cfg:?}").contains("SENTINEL"));

    assert!(
        serde_json::from_str::<ClientCredentialsConfig>(r#"{"client_id":"a","extra":1}"#).is_err()
    );
}

/// A variable that expands to whitespace leaves a blank `client_id`, refused as
/// such after expansion.
#[test]
fn blank_after_expansion_is_refused() {
    use toolkit::var_expand::ExpandVars as _;
    const VAR: &str = "AUTHN_SDK_TEST_BLANK_CLIENT_ID_9F3A";
    let mut cfg =
        ClientCredentialsConfig::new(format!("${{{VAR}}}"), SecretString::from(SECRET.to_owned()));

    temp_env::with_var(VAR, Some("   "), || cfg.expand_vars()).expect("the variable expands");

    assert_eq!(cfg.client_id, "   ");
    assert_eq!(
        cfg.validate(),
        Err(ClientCredentialsConfigError::BlankClientId)
    );
}

/// A variable holding a multi-line value is refused as malformed after expansion.
#[test]
fn a_multiline_value_after_expansion_is_refused() {
    use toolkit::var_expand::ExpandVars as _;
    const VAR: &str = "AUTHN_SDK_TEST_MULTILINE_CLIENT_ID_9F3A";
    let mut cfg =
        ClientCredentialsConfig::new(format!("${{{VAR}}}"), SecretString::from(SECRET.to_owned()));

    temp_env::with_var(VAR, Some("svc\nother"), || cfg.expand_vars())
        .expect("the variable expands");

    assert_eq!(
        cfg.validate(),
        Err(ClientCredentialsConfigError::MalformedClientId)
    );
}

// ---------------------------------------------------------------- calls

#[tokio::test]
async fn every_call_goes_to_the_api_with_the_configured_request() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "token-1")));
    let creds = ServiceCredentials::new(
        Arc::clone(&mock) as Arc<dyn AuthNResolverApi>,
        &config().with_scopes(["write", "read"]),
    )
    .unwrap();

    for _ in 0..3 {
        let ctx = creds.security_context().await.unwrap();
        assert!(
            ctx.bearer_token().unwrap().expose_secret() == "token-1",
            "the credential is the expected one"
        );
        assert_eq!(ctx.subject_id(), Uuid::from_u128(7));
    }
    let calls = mock.exchange_calls();
    assert_eq!(calls.len(), 3, "no reuse of its own");
    assert_eq!(calls[0].client_id, "svc");
    assert!(
        calls[0].client_secret.expose_secret() == SECRET,
        "the credential is the expected one"
    );
    assert_eq!(
        calls[0].scopes.as_ref().unwrap().as_slice(),
        ["read", "write"]
    );
    assert!(!calls[0].fresh);
    assert!(calls[0].replace_if_token_sha256.is_none());
}

#[tokio::test]
async fn a_rejection_and_a_call_error_stay_apart() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.exchange_returns(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::InvalidClient,
    )));
    let err = credentials(&mock).security_context().await.unwrap_err();
    assert!(matches!(
        err,
        ServiceCredentialsError::Rejected(ref r) if r.reason == RejectionReason::InvalidClient
    ));

    mock.exchange_returns(Err(CanonicalError::service_unavailable().create()));
    let err = credentials(&mock).security_context().await.unwrap_err();
    assert!(matches!(
        err,
        ServiceCredentialsError::Call(CanonicalError::ServiceUnavailable { .. })
    ));
}

#[tokio::test]
async fn refresh_without_a_rejected_bearer_makes_no_exchange() {
    let mock = Arc::new(MockAuthNResolver::new());
    let no_bearer = SecurityContext::builder()
        .subject_id(Uuid::from_u128(7))
        .subject_tenant_id(Uuid::from_u128(8))
        .build()
        .unwrap();
    let err = credentials(&mock)
        .refreshed_security_context(&no_bearer)
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceCredentialsError::NoRejectedBearer));
    mock.assert_exchange_not_called();
}

#[tokio::test]
async fn refresh_reports_the_rejected_token_and_returns_a_distinct_one() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "token-B")));
    let ctx = credentials(&mock)
        .refreshed_security_context(&context_with_bearer("token-A"))
        .await
        .unwrap();
    assert!(
        ctx.bearer_token().unwrap().expose_secret() == "token-B",
        "the credential is the expected one"
    );
    let calls = mock.exchange_calls();
    assert!(
        calls[0].replace_if_token_sha256 == Some(crate::TokenSha256::of("token-A")),
        "the request does not carry the digest of the rejected bearer"
    );
}

#[tokio::test]
async fn refresh_returning_the_same_token_or_none_is_still_rejected() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "token-A")));
    let err = credentials(&mock)
        .refreshed_security_context(&context_with_bearer("token-A"))
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceCredentialsError::StillRejected));

    mock.exchange_returns(Ok(ClientCredentialsOutcome::Issued(
        crate::models::ClientCredentialsResult::new(
            identity(),
            crate::models::CachePolicy::NoStore,
        ),
    )));
    let err = credentials(&mock)
        .refreshed_security_context(&context_with_bearer("token-A"))
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceCredentialsError::StillRejected));

    // C-16: an empty bearer (an in-process plugin, unfiltered) is no
    // replacement either.
    mock.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "")));
    let err = credentials(&mock)
        .refreshed_security_context(&context_with_bearer("token-A"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ServiceCredentialsError::StillRejected),
        "an empty bearer is never replayed"
    );
}

#[tokio::test]
async fn refresh_passes_rejections_and_call_errors_through() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.exchange_returns(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::UnauthorizedClient,
    )));
    assert!(matches!(
        credentials(&mock)
            .refreshed_security_context(&context_with_bearer("A"))
            .await,
        Err(ServiceCredentialsError::Rejected(_))
    ));
    mock.exchange_returns(Err(CanonicalError::internal("x").create()));
    assert!(matches!(
        credentials(&mock)
            .refreshed_security_context(&context_with_bearer("A"))
            .await,
        Err(ServiceCredentialsError::Call(_))
    ));
}

#[traced_test]
#[tokio::test]
async fn the_secret_never_reaches_debug_errors_or_logs() {
    let mock = Arc::new(MockAuthNResolver::new());
    let creds = credentials(&mock);
    mock.exchange_returns(Err(CanonicalError::internal("boom").create()));
    let call = creds.security_context().await.unwrap_err();
    mock.exchange_returns(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::InvalidClient,
    )));
    let rejected = creds.security_context().await.unwrap_err();
    tracing::info!(?creds, %call, %rejected, ?mock, "diagnostics");
    for text in [
        format!("{creds:?}"),
        format!("{call} {call:?}"),
        format!("{rejected} {rejected:?}"),
        format!("{mock:?}"),
    ] {
        assert!(!text.contains("SENTINEL"), "the rendered text is redacted");
    }
    assert!(logs_contain("diagnostics"));
    assert!(!logs_contain("SENTINEL"));
}

/// `Debug` shows a `client_id` by its length only: a secret mounted as the id
/// by mistake is not printed, not even truncated, and nor is a malformed one.
#[test]
fn debug_shows_a_client_id_by_its_length_only() {
    let mock = Arc::new(MockAuthNResolver::new());
    for id in [
        "id-sentinel-4b2e".repeat(8),
        "id-sentinel-4b2e\nx".to_owned(),
    ] {
        let cfg = ClientCredentialsConfig::new(id.clone(), SecretString::from(SECRET.to_owned()));
        let request = ClientCredentialsRequest::new(id.clone(), SECRET);
        let mut rendered = vec![format!("{cfg:?}"), format!("{request:?}")];
        if let Ok(creds) =
            ServiceCredentials::new(Arc::clone(&mock) as Arc<dyn AuthNResolverApi>, &cfg)
        {
            rendered.push(format!("{creds:?}"));
        }
        for text in rendered {
            assert!(!text.contains("id-sentinel"), "the id is not printed");
            assert!(
                text.contains(&format!("<{} bytes>", id.len())),
                "its length is"
            );
        }
    }
}

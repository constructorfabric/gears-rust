#![allow(clippy::expect_used, clippy::panic)]
//! Integration tests for S2S client credentials exchange.
//!
//! Uses `MockOidcServer` with its token endpoint to verify the full
//! exchange flow: credentials -> token endpoint -> JWT validation -> `SecurityContext`.

use authn_resolver_sdk::{
    AuthNResolverPluginBackend, ClientCredentialsOutcome, ClientCredentialsRequest,
    ClientCredentialsResult, RejectionReason,
};
use oidc_authn_plugin::authenticate::OidcAuthNPlugin;
use oidc_authn_plugin::claim_mapper;
use oidc_authn_plugin::config::S2sConfig;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

pub mod common;

fn make_request(client_id: &str, client_secret: &str) -> ClientCredentialsRequest {
    ClientCredentialsRequest::new(client_id, client_secret)
}

async fn exchange(
    plugin: &OidcAuthNPlugin,
    request: &ClientCredentialsRequest,
) -> Result<ClientCredentialsOutcome, CanonicalError> {
    plugin
        .exchange_client_credentials(PlatformSecurityContext::outbound_marker(), request.clone())
        .await
}

fn issued(outcome: Result<ClientCredentialsOutcome, CanonicalError>) -> ClientCredentialsResult {
    match outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => result,
        other => panic!("expected Issued, got {other:?}"),
    }
}

fn parse_url(value: &str) -> url::Url {
    url::Url::parse(value).expect("test URL should parse")
}

fn make_plugin_with_s2s(issuer: String, s2s_config: S2sConfig) -> OidcAuthNPlugin {
    make_plugin_with_s2s_and_options(
        issuer,
        s2s_config,
        claim_mapper::ClaimMapperOptions::default(),
    )
}

fn make_plugin_with_s2s_and_options(
    issuer: String,
    s2s_config: S2sConfig,
    claim_mapper_options: claim_mapper::ClaimMapperOptions,
) -> OidcAuthNPlugin {
    let jwt_config = common::base_jwt_validation_config();
    let issuer_trust = common::exact_issuer_trust(issuer).expect("trust config should build");
    let mut plugin_config = common::plugin_config();
    plugin_config.s2s = s2s_config;
    plugin_config.claim_mapper_options = claim_mapper_options;
    common::build_test_plugin(
        jwt_config,
        issuer_trust,
        plugin_config,
        oidc_authn_plugin::infra::idp_http::IdpHttpClient::insecure_for_tests(),
    )
}

#[tokio::test]
async fn s2s_exchange_valid_credentials_returns_security_context() -> anyhow::Result<()> {
    let server = common::MockOidcServer::spawn()?;
    let issuer = server.issuer("realms/platform");
    let s2s_config = S2sConfig {
        discovery_url: parse_url(&issuer),
        ..common::default_s2s_config()
    };
    let plugin = make_plugin_with_s2s(issuer, s2s_config);

    let request = make_request(common::TEST_S2S_CLIENT_ID, common::TEST_S2S_CLIENT_SECRET);
    let result = exchange(&plugin, &request).await;

    let auth_result = issued(result);
    let context = auth_result.security_context()?;
    assert_eq!(
        context.subject_tenant_id().to_string(),
        "550e8400-e29b-41d4-a716-446655440222"
    );
    assert_eq!(
        context.subject_type(),
        Some(common::TEST_S2S_DEFAULT_SUBJECT_TYPE)
    );
    assert!(
        !auth_result.access_token.is_empty(),
        "the issued token is returned"
    );
    assert!(context.expires_at().is_some(), "the expiry is carried");
    Ok(())
}

#[tokio::test]
async fn s2s_exchange_applies_shared_first_party_clients() -> anyhow::Result<()> {
    let server = common::MockOidcServer::spawn()?;
    let issuer = server.issuer("realms/platform");
    let s2s_config = S2sConfig {
        discovery_url: parse_url(&issuer),
        ..common::default_s2s_config()
    };
    let plugin = make_plugin_with_s2s_and_options(
        issuer,
        s2s_config,
        claim_mapper::ClaimMapperOptions {
            first_party_clients: vec![common::TEST_S2S_CLIENT_ID.to_owned()],
            ..claim_mapper::ClaimMapperOptions::default()
        },
    );

    let request = make_request(common::TEST_S2S_CLIENT_ID, common::TEST_S2S_CLIENT_SECRET);
    let result = exchange(&plugin, &request).await;

    let auth_result = issued(result);
    assert_eq!(
        auth_result.security_context.token_scopes,
        vec!["*".to_owned()]
    );
    Ok(())
}

#[tokio::test]
async fn s2s_exchange_applies_shared_required_claims() -> anyhow::Result<()> {
    let server = common::MockOidcServer::spawn()?;
    let issuer = server.issuer("realms/platform");
    let s2s_config = S2sConfig {
        discovery_url: parse_url(&issuer),
        ..common::default_s2s_config()
    };
    let plugin = make_plugin_with_s2s_and_options(
        issuer,
        s2s_config,
        claim_mapper::ClaimMapperOptions {
            required_claims: vec!["groups".to_owned()],
            ..claim_mapper::ClaimMapperOptions::default()
        },
    );

    let request = make_request(common::TEST_S2S_CLIENT_ID, common::TEST_S2S_CLIENT_SECRET);
    let result = exchange(&plugin, &request).await;

    // The IdP issued a token the plugin cannot use: its fault, not the caller's.
    assert!(
        matches!(result, Err(CanonicalError::Internal { .. })),
        "S2S mapping should enforce shared required claims: {result:?}"
    );
    Ok(())
}

#[tokio::test]
async fn s2s_exchange_invalid_credentials_is_rejected_as_invalid_client() -> anyhow::Result<()> {
    let server = common::MockOidcServer::spawn()?;
    let issuer = server.issuer("realms/platform");
    let s2s_config = S2sConfig {
        discovery_url: parse_url(&issuer),
        ..common::default_s2s_config()
    };
    let plugin = make_plugin_with_s2s(issuer, s2s_config);

    let request = make_request("unknown-client", "bad-secret");
    let result = exchange(&plugin, &request).await;

    assert!(
        matches!(
            result,
            Ok(ClientCredentialsOutcome::Rejected(ref rejection))
                if rejection.reason == RejectionReason::InvalidClient
        ),
        "invalid credentials should be rejected: {result:?}"
    );
    Ok(())
}

#[tokio::test]
async fn s2s_exchange_via_oidc_discovery() -> anyhow::Result<()> {
    let server = common::MockOidcServer::spawn()?;
    let issuer = server.issuer("realms/platform");
    // Use issuer-based discovery rather than explicit token_endpoint.
    let s2s_config = S2sConfig {
        discovery_url: parse_url(&issuer),
        ..common::default_s2s_config()
    };
    let plugin = make_plugin_with_s2s(issuer, s2s_config);

    let request = make_request(common::TEST_S2S_CLIENT_ID, common::TEST_S2S_CLIENT_SECRET);
    let result = exchange(&plugin, &request).await;

    issued(result);
    Ok(())
}

#[tokio::test]
async fn s2s_exchange_unreachable_discovery_returns_service_unavailable() {
    let s2s_config = S2sConfig {
        discovery_url: parse_url("http://127.0.0.1:1"),
        ..common::default_s2s_config()
    };
    let jwt_config = common::base_jwt_validation_config();
    let issuer_trust = common::exact_issuer_trust("http://127.0.0.1:1".to_owned())
        .expect("trust config should build");
    let mut plugin_config = common::plugin_config();
    plugin_config.claim_mapper = claim_mapper::default_config();
    plugin_config.s2s_claim_mapper = claim_mapper::default_config();
    plugin_config.circuit_breaker = Some(common::default_circuit_breaker_config());
    plugin_config.retry_policy = common::default_retry_policy_config();
    plugin_config.s2s = s2s_config;
    let plugin = common::build_test_plugin(
        jwt_config,
        issuer_trust,
        plugin_config,
        oidc_authn_plugin::infra::idp_http::IdpHttpClient::insecure_for_tests_with_timeout(
            std::time::Duration::from_millis(200),
        ),
    );

    let request = make_request("svc", "secret");
    let result = exchange(&plugin, &request).await;

    assert!(
        matches!(result, Err(CanonicalError::ServiceUnavailable { .. })),
        "unreachable endpoint should return ServiceUnavailable: {result:?}"
    );
}

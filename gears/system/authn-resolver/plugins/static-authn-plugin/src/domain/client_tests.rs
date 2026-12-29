// Created: 2026-04-07 by Constructor Tech
use secrecy::SecretString;

use super::*;
use crate::config::{IdentityConfig, S2sCredentialMapping, StaticAuthNPluginConfig};
use authn_resolver_sdk::RejectionReason;

fn marker() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

#[tokio::test]
async fn plugin_trait_accept_all_succeeds() {
    let service = Service::from_config(&StaticAuthNPluginConfig::accept_all());
    let plugin: &dyn AuthNResolverPluginBackend = &service;
    let result = plugin
        .authenticate(marker(), AuthenticationRequest::new("any-token"))
        .await
        .unwrap();
    assert!(matches!(result, AuthenticationOutcome::Authenticated(_)));
}

#[tokio::test]
async fn plugin_trait_empty_token_is_rejected() {
    let service = Service::from_config(&StaticAuthNPluginConfig::accept_all());
    let plugin: &dyn AuthNResolverPluginBackend = &service;
    let result = plugin
        .authenticate(marker(), AuthenticationRequest::new(""))
        .await
        .unwrap();
    assert!(
        matches!(result, AuthenticationOutcome::Rejected(ref r) if r.reason == RejectionReason::Invalid),
        "{result:?}"
    );
}

#[tokio::test]
async fn plugin_trait_s2s_valid_credentials() {
    let cfg = StaticAuthNPluginConfig {
        s2s_credentials: vec![S2sCredentialMapping {
            client_id: "svc".to_owned(),
            client_secret: SecretString::from("secret"),
            identity: IdentityConfig::default(),
            bearer_token: SecretString::from("service-token"),
        }],
        ..StaticAuthNPluginConfig::accept_all()
    };
    let service = Service::from_config(&cfg);
    let plugin: &dyn AuthNResolverPluginBackend = &service;
    let result = plugin
        .exchange_client_credentials(marker(), ClientCredentialsRequest::new("svc", "secret"))
        .await
        .unwrap();
    assert!(matches!(result, ClientCredentialsOutcome::Issued(_)));
}

#[tokio::test]
async fn plugin_trait_s2s_invalid_credentials_are_rejected() {
    let service = Service::from_config(&StaticAuthNPluginConfig::accept_all());
    let plugin: &dyn AuthNResolverPluginBackend = &service;
    let result = plugin
        .exchange_client_credentials(marker(), ClientCredentialsRequest::new("unknown", "bad"))
        .await
        .unwrap();
    assert!(
        matches!(result, ClientCredentialsOutcome::Rejected(ref r) if r.reason == RejectionReason::InvalidClient),
        "{result:?}"
    );
}

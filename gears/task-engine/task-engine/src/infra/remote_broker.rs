//! The Event Broker in another process.
//!
//! No contract of the framework stands for the broker, so the framework
//! does not wire it: the configuration names its address and the client the
//! engine signs in with. The client sends a fresh token with every request;
//! the outbox delivers for as long as the engine runs, which is longer than
//! any token lives.

use std::sync::Arc;
use std::time::Duration;

use event_broker_sdk::EventBrokerApi;
use event_broker_sdk::rest::RestBroker;
use toolkit_auth::{
    ClientCredentials, OAuthClientConfig, SecretString, TokenEndpoint, TokenProvider,
};

use crate::config::RemoteBrokerConfig;

/// How long before its end a token is replaced, and the random part on top
/// of it.
const REFRESH_BEFORE: Duration = Duration::from_secs(120);
const REFRESH_JITTER: Duration = Duration::from_secs(10);

/// A client of the broker the configuration names. Nothing is sent yet: a
/// broker or an identity provider that is away is found when the producer
/// is bound, and the bind is tried again.
///
/// # Errors
///
/// The settings are not usable, or no HTTP client can be built from them.
pub fn connect(config: &RemoteBrokerConfig) -> anyhow::Result<Arc<dyn EventBrokerApi>> {
    let token_url = config
        .token_url
        .parse()
        .map_err(|e| anyhow::anyhow!("task-engine: event_producer.broker.token_url: {e}"))?;
    let tokens = TokenProvider::new(OAuthClientConfig {
        scopes: config.scopes.clone(),
        refresh_offset: REFRESH_BEFORE,
        jitter_max: REFRESH_JITTER,
        ..OAuthClientConfig::new(
            TokenEndpoint::Direct(token_url),
            config.client_id.clone(),
            ClientCredentials::SecretBasic(SecretString::new(config.client_secret.expose())),
        )
    })
    .map_err(|e| anyhow::anyhow!("task-engine: event_producer.broker: {e}"))?;
    let broker = RestBroker::new(config.url.clone())?.with_token_provider(tokens)?;
    Ok(Arc::new(broker))
}

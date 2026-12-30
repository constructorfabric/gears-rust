//! Who a caller is, when the engine runs in a process of its own.
//!
//! The process has no `AuthN` resolver. This gear consumes the resolver of
//! the platform and gives it to the HTTP server, which checks the bearer of
//! every request with it.

use async_trait::async_trait;
use toolkit::{Gear, GearCtx};

/// Publishes the bearer authenticator over the remote `AuthN` resolver.
///
/// The settings of the consumed client are found by the name of the struct, so
/// it and the name of the gear go together.
#[toolkit::gear(name = "task-engine-authn-bridge")]
#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
#[derive(Default)]
struct TaskEngineAuthnBridge;

#[async_trait]
impl Gear for TaskEngineAuthnBridge {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }

    /// The consumed client is there after `init`, and the server reads the
    /// authenticator after `post_init`.
    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        if authn_resolver_sdk::publish_bearer_authenticator(&ctx.client_hub())? {
            tracing::info!("bearer tokens are checked by the AuthN resolver of the platform");
        }
        Ok(())
    }
}

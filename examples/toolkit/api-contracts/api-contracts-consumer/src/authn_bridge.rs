//! The `authn-bridge` gear (feature `oop_remote_authn`): tenant-plane `AuthN` for a
//! worker without a local resolver (authn-resolver DESIGN §3.8).
//!
//! `#[toolkit::consumes]` wires `AuthNResolverApi` for this gear: with no resolver in
//! the process, a client resolving `authn-resolver` in the directory, which also
//! gates readiness until a dedicated resolver registers. In `post_init`, after that
//! wiring and before the `OoP` host reads the hub, the bridge publishes a
//! `DynBearerAuthenticator` over it. An authenticator registered explicitly keeps
//! precedence.

use anyhow::Result;
use async_trait::async_trait;
use toolkit::{Gear, GearCtx};

/// Publishes the tenant bearer authenticator over the consumed `AuthN` resolver.
#[toolkit::gear(name = "authn-bridge")]
#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
#[derive(Default)]
struct AuthnBridge;

#[async_trait]
impl Gear for AuthnBridge {
    async fn init(&self, _ctx: &GearCtx) -> Result<()> {
        Ok(())
    }

    async fn post_init(&self, ctx: &GearCtx) -> Result<()> {
        if authn_resolver_sdk::publish_bearer_authenticator(&ctx.client_hub())? {
            tracing::info!("tenant bearer authenticator published over the remote AuthN resolver");
        }
        Ok(())
    }
}

//! Tenant-plane `AuthN` for workers without a local resolver
//! (`oop_remote_authn`, authn-resolver DESIGN §3.8).
//!
//! `#[toolkit::consumes]` gates readiness on directory resolution. In `post_init`,
//! publish a `DynBearerAuthenticator` over the wired `AuthNResolverApi` before
//! the `OoP` host reads the hub. An explicit authenticator takes precedence.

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

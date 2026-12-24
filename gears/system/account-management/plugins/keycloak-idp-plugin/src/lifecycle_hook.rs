//! The plugin's principal-lifecycle hook.
//!
//! The plugin keeps a copy of a tenant's name: a `mode = created` realm
//! carries it as its `displayName`, which stock sign-in pages show. When AM
//! erases a deleted tenant's name it tells the gears that keep copies
//! through [`PrincipalLifecycleEvent::TenantErased`]; this hook is how the
//! plugin hears it. Every other event is handled by the existing
//! `IdpPluginClient` calls (the realm goes at `deprovision_tenant`), so the
//! hook accepts it without doing anything.

use std::sync::Arc;

use account_management_sdk::{
    PrincipalLifecycleEvent, PrincipalLifecycleHookError, PrincipalLifecycleHookV1,
};
use async_trait::async_trait;
use toolkit_security::SecurityContext;

use crate::domain::error::{KcStatusKind, PluginError};
use crate::domain::tenant_facade::TenantFacade;

/// Replaces the realm display name of an erased tenant.
pub struct KeycloakLifecycleHook {
    /// The facade that owns the tenant's realm and replaces its display
    /// name.
    pub(crate) tenant_facade: Arc<TenantFacade>,
}

#[async_trait]
impl PrincipalLifecycleHookV1 for KeycloakLifecycleHook {
    async fn on_event(
        &self,
        ctx: &SecurityContext,
        event: &PrincipalLifecycleEvent,
    ) -> Result<(), PrincipalLifecycleHookError> {
        match event {
            PrincipalLifecycleEvent::TenantErased { tenant_id } => self
                .tenant_facade
                .erase_realm_display_name(ctx, *tenant_id)
                .await
                .map(|_updated| ())
                .map_err(|err| translate_hook_failure(&err)),
            // `#[non_exhaustive]`: an event this plugin does not act on is
            // handled, per the hook contract.
            _ => Ok(()),
        }
    }
}

/// Transient Keycloak or `CredStore` failures are retryable (AM answers 503
/// and the erasure is retried); anything else needs an operator.
///
/// A 2xx reaches here when its body could not be read or decoded: the
/// transport keeps the observed status on a body-read failure (see
/// `kc_http`), the token fetch keeps it on a token response it cannot
/// decode, and the erasure's realm read keeps it on a realm body it cannot
/// decode. Each is a blip on the way back, not a refusal. Treating it as
/// terminal would park the tenant's hard delete for an operator.
fn translate_hook_failure(err: &PluginError) -> PrincipalLifecycleHookError {
    let retryable = match err {
        PluginError::KcRest {
            status: KcStatusKind::Http(200..=299),
            ..
        }
        | PluginError::CredStoreRead { .. } => true,
        PluginError::KcRest { status, .. } => status.is_retryable(),
        _ => false,
    };
    if retryable {
        PrincipalLifecycleHookError::Retryable {
            detail: err.to_string(),
        }
    } else {
        PrincipalLifecycleHookError::Terminal {
            detail: err.to_string(),
        }
    }
}

#[cfg(test)]
#[path = "lifecycle_hook_tests.rs"]
mod lifecycle_hook_tests;

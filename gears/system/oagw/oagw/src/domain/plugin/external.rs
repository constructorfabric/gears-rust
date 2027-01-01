//! Auth plugins supplied by other gears (ADR-0024), as writes see them: where
//! they are looked up, which credential keys they declare and what they say
//! about an `auth.config`. The plugin's own code is not trusted to return: a
//! panic refuses the write.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use oagw_sdk::plugin::AuthPlugin;
use toolkit_macros::domain_model;

use crate::domain::error::DomainError;
use crate::domain::gts_helpers::AUTH_PLUGIN_SCHEMA;
use crate::domain::model::AuthConfig;
use crate::domain::plugin::PluginError;
use crate::domain::plugin::credentials::{CREDENTIAL_KEYS, CredentialKey};

/// Instance segments under this prefix are the gateway's: its built-in
/// plugins, the catalog-only ids and the ones it adds later.
const RESERVED_INSTANCES: &str = "cf.core.oagw.";

/// Looks up the auth plugins other gears registered.
pub(crate) trait ExternalAuthPlugins: Send + Sync {
    /// The plugin registered under `plugin_id`. Call it only with an id
    /// [`is_external_id`] accepts.
    fn find(&self, plugin_id: &str) -> Option<Arc<dyn AuthPlugin>>;
}

/// No other gear supplies a plugin.
#[domain_model]
pub(crate) struct NoExternalAuthPlugins;

impl ExternalAuthPlugins for NoExternalAuthPlugins {
    fn find(&self, _: &str) -> Option<Arc<dyn AuthPlugin>> {
        None
    }
}

/// Whether `id` can name another gear's auth plugin: a well-formed instance
/// of the auth plugin type outside the gateway's own namespace.
pub(crate) fn is_external_id(id: &str) -> bool {
    id.strip_prefix(AUTH_PLUGIN_SCHEMA)
        .is_some_and(|instance| !instance.starts_with(RESERVED_INSTANCES))
        && gts::GtsId::try_new(id).is_ok_and(|id| !id.is_type())
}

/// The plugin another gear registered under `plugin_id`; never for an id of
/// the gateway's own namespace, whatever is registered there.
pub(crate) fn find_external(
    plugins: &dyn ExternalAuthPlugins,
    plugin_id: &str,
) -> Option<Arc<dyn AuthPlugin>> {
    is_external_id(plugin_id)
        .then(|| plugins.find(plugin_id))
        .flatten()
}

/// Run a synchronous plugin method, containing a panic. The payload is
/// dropped: it may quote what the plugin was working on.
pub(crate) fn contained<T>(call: impl FnOnce() -> T) -> Result<T, PluginError> {
    catch_unwind(AssertUnwindSafe(call))
        .map_err(|_| PluginError::Internal("the auth plugin panicked".into()))
}

/// The credential keys a write checks for `auth` besides
/// [`CREDENTIAL_KEYS`]: the ones another gear's plugin declares.
pub(crate) fn declared_keys(
    plugins: &dyn ExternalAuthPlugins,
    auth: &AuthConfig,
) -> Result<Vec<CredentialKey>, DomainError> {
    let Some(plugin) = find_external(plugins, &auth.plugin_type) else {
        return Ok(Vec::new());
    };
    let declared = contained(|| plugin.credential_keys()).map_err(refused)?;
    Ok(declared
        .iter()
        .map(|k| CredentialKey {
            key: k.key(),
            field: k.field(),
        })
        .filter(|k| CREDENTIAL_KEYS.iter().all(|known| known.key != k.key))
        .collect())
}

/// Ask another gear's plugin about the config an upstream write carries.
pub(crate) fn validate_external_config(
    plugins: &dyn ExternalAuthPlugins,
    auth: &AuthConfig,
) -> Result<(), DomainError> {
    let Some(plugin) = find_external(plugins, &auth.plugin_type) else {
        return Ok(());
    };
    let empty = std::collections::HashMap::new();
    let config = auth.config.as_ref().unwrap_or(&empty);
    contained(|| plugin.validate_config(config))
        .map_err(refused)?
        .map_err(|v| {
            DomainError::validation_for(v.field(), oagw_sdk::field::VALIDATION, v.to_string())
        })
}

/// A write the plugin's own failure stops.
fn refused(e: PluginError) -> DomainError {
    DomainError::Internal {
        message: format!("auth.type: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::gts_helpers::{
        BEARER_AUTH_PLUGIN_ID, GUARD_PLUGIN_SCHEMA, IMPLEMENTED_AUTH_PLUGIN_IDS,
    };
    use toolkit_gts::gts_id;

    #[test]
    fn only_foreign_auth_plugin_instances_are_external() {
        assert!(is_external_id(gts_id!(
            "cf.core.oagw.auth_plugin.v1~acme.auth.oagw.token.v1"
        )));
        for id in IMPLEMENTED_AUTH_PLUGIN_IDS {
            assert!(!is_external_id(id), "{id}");
        }
        for id in [
            BEARER_AUTH_PLUGIN_ID,
            // Not taken yet, still the gateway's.
            gts_id!("cf.core.oagw.auth_plugin.v1~cf.core.oagw.future.v1"),
            AUTH_PLUGIN_SCHEMA,
            &format!("{AUTH_PLUGIN_SCHEMA}not an id"),
            &format!("{GUARD_PLUGIN_SCHEMA}acme.auth.oagw.token.v1"),
            "",
        ] {
            assert!(!is_external_id(id), "{id}");
        }
    }
}

//! Runs an auth plugin supplied by another gear (ADR-0024) as one of the
//! gateway's own: finds it in the `ClientHub`, hands it only the secrets it
//! declared, and checks what it returns.
//!
//! Panics and timeouts are contained by the proxy, for every auth plugin
//! alike (`waiting::track`, `signing`).

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use credstore_sdk::CredStoreClientV2;
use http::HeaderName;
use oagw_sdk::plugin as sdk;
use sdk::{CredentialErrorKind, CredentialKey};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit_http_proxy::sanitize::is_dropped_request_header;
use toolkit_security::SecurityContext;
use zeroize::Zeroizing;

use crate::domain::gateway_headers::is_gateway_owned_header;
use crate::domain::gts_helpers::{CATALOG_ONLY_AUTH_PLUGIN_IDS, IMPLEMENTED_AUTH_PLUGIN_IDS};
use crate::domain::plugin::credentials::{credstore_error_kind, parse_credential_ref};
use crate::domain::plugin::external::{ExternalAuthPlugins, contained};
use crate::domain::plugin::{
    AuthContext, AuthPlugin, PluginError, QueryChange, SigningBody, SigningContext, SigningOutput,
};
use crate::infra::plugin::read_credential;

/// The auth plugins bound in the `ClientHub` by the id of their admitted GTS
/// instance. Looked up per use, so a gear that initializes after OAGW is
/// found too.
pub(crate) struct HubAuthPlugins {
    hub: Arc<ClientHub>,
}

impl HubAuthPlugins {
    /// Look plugins up in `hub`.
    pub(crate) fn new(hub: Arc<ClientHub>) -> Self {
        Self { hub }
    }

    /// Refuse to start when a gear bound a plugin under one of the
    /// gateway's own ids. Such a plugin would never run (the lookup skips
    /// those ids); failing tells its author so.
    pub(crate) fn ensure_builtin_ids_are_free(hub: &ClientHub) -> anyhow::Result<()> {
        for id in IMPLEMENTED_AUTH_PLUGIN_IDS
            .iter()
            .chain(CATALOG_ONLY_AUTH_PLUGIN_IDS)
        {
            anyhow::ensure!(
                hub.try_get_scoped::<dyn sdk::AuthPlugin>(&ClientScope::gts_id(id))
                    .is_none(),
                "oagw: another gear registered an auth plugin under the built-in id '{id}'"
            );
        }
        Ok(())
    }
}

impl ExternalAuthPlugins for HubAuthPlugins {
    fn find(&self, plugin_id: &str) -> Option<Arc<dyn sdk::AuthPlugin>> {
        self.hub
            .try_get_scoped::<dyn sdk::AuthPlugin>(&ClientScope::gts_id(plugin_id))
    }
}

/// One request's use of another gear's plugin.
pub(crate) struct ExternalAuthPlugin {
    plugin: Arc<dyn sdk::AuthPlugin>,
    credstore: Arc<dyn CredStoreClientV2>,
    keys: &'static [CredentialKey],
    signs: bool,
    /// The plugin panicked when asked what it needs. It gets no request.
    broken: bool,
    /// The credential headers `authenticate` set. With one, `sign` may set
    /// nothing, but it may not blank any of them.
    credentials: OnceLock<Vec<HeaderName>>,
}

impl ExternalAuthPlugin {
    /// Prepare `plugin` for one request. A panic here fails the request in
    /// `authenticate`, as a panic of the plugin and not as a missing one.
    pub(crate) fn new(
        plugin: Arc<dyn sdk::AuthPlugin>,
        credstore: Arc<dyn CredStoreClientV2>,
    ) -> Self {
        let needs = contained(|| (plugin.credential_keys(), plugin.signs()));
        let broken = needs.is_err();
        let (keys, signs) = needs.unwrap_or_default();
        Self {
            plugin,
            credstore,
            keys,
            signs,
            broken,
            credentials: OnceLock::new(),
        }
    }

    fn secrets<'a>(
        &'a self,
        config: &'a HashMap<String, String>,
        security_context: &'a SecurityContext,
    ) -> DeclaredSecrets<'a> {
        DeclaredSecrets {
            credstore: self.credstore.as_ref(),
            keys: self.keys,
            config,
            security_context,
        }
    }
}

/// Reads the secrets a plugin declared, as the calling tenant.
struct DeclaredSecrets<'a> {
    credstore: &'a dyn CredStoreClientV2,
    keys: &'static [CredentialKey],
    config: &'a HashMap<String, String>,
    security_context: &'a SecurityContext,
}

impl DeclaredSecrets<'_> {
    fn call<'b>(&'b self) -> sdk::PluginCall<'b> {
        sdk::PluginCall::new(
            self.security_context.subject_tenant_id(),
            self.security_context.subject_id(),
            self.config,
            self,
        )
    }
}

#[async_trait]
impl sdk::CredentialReader for DeclaredSecrets<'_> {
    async fn read(&self, key: CredentialKey) -> Result<sdk::Credential, sdk::CredentialError> {
        let error = |kind, reason| sdk::CredentialError::new(key, kind, reason);
        if !self.keys.contains(&key) {
            return Err(error(
                CredentialErrorKind::Undeclared,
                "not a credential key the auth plugin declares",
            ));
        }
        let Some(reference) = self.config.get(key.key()) else {
            return Err(error(CredentialErrorKind::NotConfigured, "not configured"));
        };
        let reference = parse_credential_ref(reference)
            .map_err(|e| error(CredentialErrorKind::NotAccessible, credstore_error_kind(&e)))?;
        let secret = read_credential(self.credstore, self.security_context, key.key(), &reference)
            .await
            .map_err(|e| match e {
                PluginError::SecretNotFound { kind, .. } => {
                    error(CredentialErrorKind::NotAccessible, kind)
                }
                PluginError::CredentialStoreUnavailable { retry_after, .. } => error(
                    CredentialErrorKind::StoreUnavailable,
                    "credential store unavailable",
                )
                .with_retry_after(retry_after),
                _ => error(CredentialErrorKind::Internal, "credential store error"),
            })?;
        Ok(sdk::Credential::new(Zeroizing::new(
            secret.as_bytes().to_vec(),
        )))
    }
}

/// The gateway's error for a plugin's.
fn plugin_error(e: sdk::PluginError) -> PluginError {
    use sdk::PluginError as E;
    match e {
        E::Credential(e) => match e.kind() {
            CredentialErrorKind::NotAccessible => PluginError::SecretNotFound {
                key: e.key().key(),
                kind: e.reason(),
            },
            CredentialErrorKind::StoreUnavailable => PluginError::CredentialStoreUnavailable {
                detail: format!("credential store unavailable for {}", e.key().field()),
                retry_after: e.retry_after(),
            },
            CredentialErrorKind::Undeclared | CredentialErrorKind::NotConfigured => {
                PluginError::InvalidConfig(e.to_string())
            }
            _ => PluginError::Internal(e.to_string()),
        },
        E::TokenEndpointUnavailable(detail) => PluginError::IdpUnavailable(detail.to_owned()),
        E::InvalidTokenResponse(detail) => PluginError::IdpInvalidResponse(detail.to_owned()),
        E::Rejected(detail) => PluginError::AuthFailed(detail.to_owned()),
        E::InvalidConfig(detail) => PluginError::InvalidConfig(detail.to_owned()),
        E::InvalidRequest { field, detail } => PluginError::InvalidRequest {
            field,
            detail: detail.to_owned(),
        },
        E::Internal(detail) => PluginError::Internal(detail.to_owned()),
        // A variant a later SDK adds stops the request too.
        _ => PluginError::Internal("the auth plugin failed".to_owned()),
    }
}

/// Refuse a header `authenticate` may not set, by the rules the signing
/// phase already applies to every plugin. The error names no value. Returns
/// the headers that carry a value.
fn check_headers(headers: &[(String, String)]) -> Result<Vec<HeaderName>, PluginError> {
    let mut seen: Vec<HeaderName> = Vec::with_capacity(headers.len());
    let mut credentials = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let header = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            PluginError::InvalidConfig("the auth plugin set an invalid header name".into())
        })?;
        if is_gateway_owned_header(header.as_str()) || is_dropped_request_header(&header) {
            return Err(PluginError::InvalidConfig(format!(
                "the auth plugin may not set header {header}"
            )));
        }
        if seen.contains(&header) {
            return Err(PluginError::InvalidConfig(format!(
                "the auth plugin sets header {header} twice"
            )));
        }
        if !is_blank(value.as_bytes()) {
            credentials.push(header.clone());
        }
        seen.push(header);
    }
    Ok(credentials)
}

/// Whether a header value is empty or whitespace, which no upstream takes
/// for a credential.
fn is_blank(value: &[u8]) -> bool {
    value.trim_ascii().is_empty()
}

/// A plugin that returned without setting anything.
fn nothing_set() -> PluginError {
    PluginError::Internal("the auth plugin set no credential on the request".into())
}

#[async_trait]
impl AuthPlugin for ExternalAuthPlugin {
    async fn authenticate(&self, ctx: &mut AuthContext) -> Result<(), PluginError> {
        if self.broken {
            return Err(PluginError::Internal("the auth plugin panicked".into()));
        }
        let headers = {
            let secrets = self.secrets(&ctx.config, &ctx.security_context);
            let mut plugin_ctx = sdk::AuthContext::new(secrets.call());
            self.plugin
                .authenticate(&mut plugin_ctx)
                .await
                .map_err(plugin_error)?;
            plugin_ctx.into_set_headers()
        };
        let credentials = check_headers(&headers)?;
        if credentials.is_empty() && !self.signs {
            return Err(nothing_set());
        }
        // Set once: an adapter serves one request.
        let _ = self.credentials.set(credentials);
        ctx.set_headers.extend(headers);
        Ok(())
    }

    fn signs(&self) -> bool {
        self.signs
    }

    fn signs_body(&self, config: &HashMap<String, String>, declared_len: Option<u64>) -> bool {
        // After a panic, buffer: `sign` then sees the whole body.
        contained(|| self.plugin.signs_body(config, declared_len)).unwrap_or(true)
    }

    /// The proxy checks the returned headers and query, as for every signer.
    async fn sign(&self, ctx: &SigningContext) -> Result<SigningOutput, PluginError> {
        let mut request = sdk::SigningRequest::new(
            ctx.method.as_str(),
            ctx.scheme.as_str(),
            ctx.host.as_str(),
            ctx.port,
            ctx.path.as_str(),
        );
        request.path_rewritten = ctx.path_rewritten;
        request.query.clone_from(&ctx.query);
        request.headers.clone_from(&ctx.headers);
        request.body = match &ctx.body {
            SigningBody::Buffered(bytes) => sdk::SigningBody::Buffered(bytes.clone()),
            SigningBody::Streamed => sdk::SigningBody::Streamed,
        };
        let secrets = self.secrets(&ctx.config, &ctx.security_context);
        let output = self
            .plugin
            .sign(&sdk::SigningContext::new(secrets.call(), request))
            .await
            .map_err(plugin_error)?;
        // Dropping the query, or sending it as it was, adds no credential.
        let signed = output.set_headers.iter().any(|(_, v)| !is_blank(v))
            || matches!(&output.query, sdk::QueryChange::Replace(query)
                if !query.is_empty() && Some(query) != ctx.query.as_ref());
        let credentials = self.credentials.get().map_or(&[][..], Vec::as_slice);
        let blanked = output.set_headers.iter().any(|(name, value)| {
            is_blank(value)
                && credentials
                    .iter()
                    .any(|c| c.as_str().eq_ignore_ascii_case(name))
        });
        if blanked || (!signed && credentials.is_empty()) {
            return Err(nothing_set());
        }
        Ok(SigningOutput {
            set_headers: output.set_headers,
            query: match output.query {
                sdk::QueryChange::Keep => QueryChange::Keep,
                sdk::QueryChange::Remove => QueryChange::Remove,
                sdk::QueryChange::Replace(query) => QueryChange::Replace(query),
                _ => {
                    return Err(PluginError::Internal(
                        "the auth plugin returned an unknown query change".into(),
                    ));
                }
            },
        })
    }
}

#[cfg(test)]
#[path = "external_tests.rs"]
mod tests;

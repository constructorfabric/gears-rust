//! Domain service for the `AuthN` resolver.
//!
//! Plugin discovery is lazy: resolved on the first API call, over the
//! database-backed catalogue of `PlatformTypesRegistryApi`.

use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::client_id::{LoggedClientId, is_well_formed_client_id};
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthNResolverPluginSpecV1, AuthenticationOutcome,
    AuthenticationRequest, ClientCredentialsOutcome, ClientCredentialsRequest, Rejection,
    RejectionReason, WireSecurityContext,
};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::plugins::{GtsPluginSelector, choose_registered_plugin_instance, is_discovery_outage};
use toolkit::telemetry::ThrottledLog;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::PlatformSecurityContext;
use tracing::info;
use types_registry_sdk::{
    GtsIdPattern, ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
};

use super::error::{DomainError, normalize_backend_error};

/// Throttle interval for unavailable plugin warnings.
const UNAVAILABLE_LOG_THROTTLE: Duration = Duration::from_secs(10);

/// Why the start-up selection check ended without a plugin on shutdown.
const SELECTION_CANCELLED: &str = "the AuthN resolver stopped before a plugin was selected";

/// The start-up selection check's retry delays.
const SELECTION_RETRY_MIN: Duration = Duration::from_secs(1);
const SELECTION_RETRY_MAX: Duration = Duration::from_secs(10);

/// Bounds cold catalogue listing and concurrent selection waits, including REST
/// page retries. Expiry returns a retryable registry outage without caching.
const DISCOVERY_BUDGET: Duration = Duration::from_secs(30);

/// `AuthN` resolver service.
///
/// Discovers plugins via types-registry and delegates authentication calls.
/// Both bindings validate requests, normalise backend errors
/// ([`normalize_backend_error`]) and reject nil subjects or tenants as
/// `Internal`. Both check known expiry before returning a plugin success.
/// Log only categories and rejection reasons.
///
/// The selection is process-wide, so it is read on the platform plane: no tenant
/// credential is needed — or available — to find the plugin that validates one.
#[domain_model]
pub struct Service {
    hub: Arc<ClientHub>,
    vendor: String,
    selector: GtsPluginSelector,
    unavailable_log_throttle: ThrottledLog,
    selection_log_throttle: ThrottledLog,
}

impl Service {
    /// Creates a new service with lazy plugin resolution.
    #[must_use]
    pub fn new(hub: Arc<ClientHub>, vendor: String) -> Self {
        Self {
            hub,
            vendor,
            selector: GtsPluginSelector::new(),
            unavailable_log_throttle: ThrottledLog::new(UNAVAILABLE_LOG_THROTTLE),
            selection_log_throttle: ThrottledLog::new(UNAVAILABLE_LOG_THROTTLE),
        }
    }

    /// A failed plugin selection, logged by its reason code and the configured
    /// vendor, at most once per throttle interval: every request repeats it.
    fn refuse_selection(&self, operation: &'static str, err: DomainError) -> CanonicalError {
        let reason = err.reason();
        let canonical = err.into_canonical();
        if self.selection_log_throttle.should_log() {
            tracing::warn!(
                operation,
                vendor = %self.vendor,
                reason,
                category = canonical.title(),
                "authn_resolver: no AuthN plugin could be selected"
            );
        }
        canonical
    }

    /// Wait until a plugin can be selected, for the dedicated role's start-up:
    /// a registry outage is retried (capped backoff) until `cancel`; a
    /// configuration mismatch fails at once.
    ///
    /// # Errors
    ///
    /// No bound plugin of the configured vendor, an invalid plugin instance or
    /// an internal fault: named by reason code and vendor, never by the
    /// registry's text. Cancellation before a selection is an error too, so
    /// start-up never goes on as if a plugin had been selected.
    pub async fn await_selection(&self, cancel: &CancellationToken) -> anyhow::Result<()> {
        let mut delay = SELECTION_RETRY_MIN;
        loop {
            let selection = tokio::select! {
                () = cancel.cancelled() => anyhow::bail!(SELECTION_CANCELLED),
                selection = self.get_plugin() => selection,
            };
            let Err(err) = selection else {
                return Ok(());
            };
            let reason = err.reason();
            if !matches!(
                err,
                DomainError::TypesRegistryUnavailable(_) | DomainError::PluginUnavailable { .. }
            ) {
                anyhow::bail!(
                    "the AuthN resolver cannot serve: {reason} for vendor '{}' (check \
                     `gears.authn-resolver.config.vendor` and the linked AuthN plugins)",
                    self.vendor
                );
            }
            if self.selection_log_throttle.should_log() {
                tracing::warn!(
                    vendor = %self.vendor,
                    reason,
                    "authn_resolver: waiting for an AuthN plugin before serving"
                );
            }
            tokio::select! {
                () = cancel.cancelled() => anyhow::bail!(SELECTION_CANCELLED),
                () = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(SELECTION_RETRY_MAX);
        }
    }

    /// Lazily resolves and returns the plugin client.
    async fn get_plugin(&self) -> Result<Arc<dyn AuthNResolverPluginBackend>, DomainError> {
        let instance_id = self
            .selector
            .get_or_init_with_timeout(
                DISCOVERY_BUDGET,
                || self.resolve_plugin(),
                DomainError::TypesRegistryUnavailable,
            )
            .await?;
        let scope = ClientScope::gts_id(instance_id.as_ref());

        if let Some(client) = self
            .hub
            .try_get_scoped::<dyn AuthNResolverPluginBackend>(&scope)
        {
            Ok(client)
        } else {
            if self.unavailable_log_throttle.should_log() {
                tracing::warn!(
                    plugin_gts_id = %instance_id,
                    vendor = %self.vendor,
                    "Plugin client not registered yet"
                );
            }
            Err(DomainError::PluginUnavailable {
                gts_id: instance_id.to_string(),
                reason: "client not registered yet".into(),
            })
        }
    }

    /// Resolves the plugin instance from types-registry.
    ///
    /// List every page and keep only locally registered scoped clients, excluding
    /// stale instances from earlier boots. Read failures are returned without caching.
    #[tracing::instrument(skip_all, fields(vendor = %self.vendor))]
    async fn resolve_plugin(&self) -> Result<String, DomainError> {
        info!("Resolving authn_resolver plugin");

        let registry = self
            .hub
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| DomainError::TypesRegistryUnavailable(e.to_string()))?;

        let plugin_type_id = AuthNResolverPluginSpecV1::gts_type_id();
        let pattern = GtsIdPattern::try_new(plugin_type_id.as_ref())
            .map_err(|e| DomainError::Internal(e.to_string()))?;
        let instances = registry
            .list_instances(
                &PlatformSecurityContext::outbound_marker(),
                ListEntitiesRequest::matching(pattern),
            )
            .await
            .map_err(registry_failure)?;

        let gts_id = choose_registered_plugin_instance::<
            AuthNResolverPluginSpecV1,
            dyn AuthNResolverPluginBackend,
        >(
            &self.hub,
            &self.vendor,
            instances
                .iter()
                .map(|instance| (instance.id.as_ref(), instance.content.as_ref())),
        )?;
        info!(plugin_gts_id = %gts_id, "Selected authn_resolver plugin instance");

        Ok(gts_id)
    }

    /// Validate a bearer token via the selected plugin.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for an empty token; `ServiceUnavailable` when no
    /// plugin is available; a normalised backend error otherwise. A rejected
    /// token is `Ok(Rejected)`, also one that breaks the contract's bearer
    /// rule (too long, or a C0 control byte), without a plugin call.
    #[tracing::instrument(skip_all, fields(fresh = req.fresh))]
    pub async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        const OP: &str = "authenticate";
        if req.bearer_token.is_empty() {
            return Err(refuse(
                OP,
                DomainError::EmptyField {
                    field: "bearer_token",
                },
            ));
        }
        if req.breaks_bearer_rule() {
            let rejection = Rejection::new(RejectionReason::Invalid);
            log_rejection(OP, &rejection);
            return Ok(AuthenticationOutcome::Rejected(rejection));
        }
        let plugin = self
            .get_plugin()
            .await
            .map_err(|e| self.refuse_selection(OP, e))?;
        let presented = req.bearer_token.clone();
        match plugin.authenticate(ctx, req).await {
            Ok(AuthenticationOutcome::Authenticated(mut result)) => {
                checked_identity(OP, &result.security_context)?;
                // Omit an identical token. The caller already falls back to the presented bearer.
                if result.access_token.as_ref().is_some_and(|token| {
                    toolkit_security::crypto::constant_time_eq(
                        token.expose_secret().as_bytes(),
                        presented.expose_secret().as_bytes(),
                    )
                }) {
                    result.access_token = None;
                }
                if expired(&result.security_context) {
                    let rejection = Rejection::new(RejectionReason::Expired);
                    log_rejection(OP, &rejection);
                    return Ok(AuthenticationOutcome::Rejected(rejection));
                }
                Ok(AuthenticationOutcome::Authenticated(result))
            }
            Ok(AuthenticationOutcome::Rejected(rejection)) => {
                log_rejection(OP, &rejection);
                Ok(AuthenticationOutcome::Rejected(rejection))
            }
            Ok(_) => Err(unusable(OP)),
            Err(err) => Err(backend_failure(OP, &err)),
        }
    }

    /// Exchange client credentials via the selected plugin.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for an empty `client_id` or `client_secret`, or a
    /// `client_id` outside printable ASCII (RFC 6749 `VSCHAR`);
    /// `ServiceUnavailable` when no plugin is available or the issued token
    /// has already expired. Backend errors are normalised (`Unimplemented`
    /// when the plugin has no exchange).
    /// Rejected credentials are `Ok(Rejected)`.
    #[tracing::instrument(skip_all, fields(client_id = tracing::field::Empty, fresh = req.fresh))]
    pub async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        const OP: &str = "exchange_client_credentials";
        if req.client_id.trim().is_empty() {
            return Err(refuse(OP, DomainError::EmptyField { field: "client_id" }));
        }
        if !is_well_formed_client_id(&req.client_id) {
            return Err(refuse(
                OP,
                DomainError::MalformedField {
                    field: "client_id",
                    rule: "must be printable ASCII (RFC 6749 VSCHAR)",
                },
            ));
        }
        // Recorded only once well formed, as a bounded prefix.
        tracing::Span::current().record(
            "client_id",
            tracing::field::display(LoggedClientId(&req.client_id)),
        );
        if req.client_secret.is_empty() {
            return Err(refuse(
                OP,
                DomainError::EmptyField {
                    field: "client_secret",
                },
            ));
        }
        let plugin = self
            .get_plugin()
            .await
            .map_err(|e| self.refuse_selection(OP, e))?;
        match plugin.exchange_client_credentials(ctx, req).await {
            Ok(ClientCredentialsOutcome::Issued(result)) => {
                checked_identity(OP, &result.security_context)?;
                // An empty bearer is no credential; an absent one is an
                // issuance without a token (a supported outcome).
                if result
                    .access_token
                    .as_ref()
                    .is_some_and(authn_resolver_sdk::WireSecret::is_empty)
                {
                    return Err(unusable(OP));
                }
                if expired(&result.security_context) {
                    tracing::warn!(operation = OP, "the issued token expired before delivery");
                    return Err(CanonicalError::service_unavailable()
                        .with_detail("the issued token expired before delivery")
                        .create());
                }
                Ok(ClientCredentialsOutcome::Issued(result))
            }
            Ok(ClientCredentialsOutcome::Rejected(rejection)) => {
                log_rejection(OP, &rejection);
                // Only inbound rejections may grant reuse. S2S has its own backoff.
                Ok(ClientCredentialsOutcome::Rejected(Rejection::new(
                    rejection.reason,
                )))
            }
            Ok(_) => Err(unusable(OP)),
            Err(err) => Err(backend_failure(OP, &err)),
        }
    }
}

/// A request the resolver refuses itself, logged by reason code and category.
fn refuse(operation: &'static str, err: DomainError) -> CanonicalError {
    let reason = err.reason();
    let canonical = err.into_canonical();
    tracing::warn!(
        operation,
        reason,
        category = canonical.title(),
        "authn_resolver call failed"
    );
    canonical
}

/// A backend error, normalised and logged by category only.
fn backend_failure(operation: &'static str, err: &CanonicalError) -> CanonicalError {
    let normalized = normalize_backend_error(err);
    tracing::warn!(
        operation,
        backend_category = err.title(),
        category = normalized.title(),
        "authn_resolver call failed"
    );
    normalized
}

/// A rejection: an answer, logged without the credential or any fingerprint.
fn log_rejection(operation: &'static str, rejection: &Rejection) {
    tracing::info!(
        operation,
        reason = rejection.reason.as_str(),
        "authn_resolver rejected the credential"
    );
}

/// A success the resolver cannot hand out.
fn unusable(operation: &'static str) -> CanonicalError {
    tracing::error!(
        operation,
        "authn_resolver: the plugin returned an unusable success"
    );
    CanonicalError::internal("the AuthN plugin returned an unusable result").create()
}

/// A success must name a subject and a tenant: a nil id is how an anonymous
/// context is represented, and a success must never become anonymous.
fn checked_identity(
    operation: &'static str,
    identity: &WireSecurityContext,
) -> Result<(), CanonicalError> {
    if identity.is_usable() {
        Ok(())
    } else {
        Err(unusable(operation))
    }
}

/// A credential can expire between plugin validation and delivery.
fn expired(identity: &WireSecurityContext) -> bool {
    identity
        .expires_at
        .is_some_and(|at| at <= time::UtcDateTime::now())
}

/// Registry availability failures map to retryable `TypesRegistryUnavailable` (503);
/// malformed pages, credential refusals and contract faults remain internal.
fn registry_failure(error: CanonicalError) -> DomainError {
    if is_discovery_outage(&error) {
        DomainError::TypesRegistryUnavailable(error.to_string())
    } else {
        DomainError::from(error)
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod service_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "boundary_tests.rs"]
mod boundary_tests;

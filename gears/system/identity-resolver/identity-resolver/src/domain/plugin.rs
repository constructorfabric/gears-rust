//! The plugin behind the resolver: one is selected, and a call of it always ends in an
//! answer or in an error with a fixed text.
//!
//! [`SelectedPlugin`] keeps the id of the selected plugin and nothing else: every call
//! reaches the plugin, so a change is seen by the next call.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use identity_resolver_sdk::{IdentityResolverPluginBackend, IdentityResolverPluginSpecV1};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::plugins::{
    GtsPluginSelector, call_contained, choose_registered_plugin_instance, is_discovery_outage,
};
use toolkit::telemetry::ThrottledLog;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    GtsIdPattern, ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
};

use super::error::{DomainError, invalid_answer, no_result, normalize_plugin_error};
use super::ports::{Operation, Outcome, ResolverMetrics};

/// The shortest time between two warnings of one kind: a failure repeats with
/// every request.
const WARNING_THROTTLE: Duration = Duration::from_secs(10);

/// Bounds the selection of the plugin, including the wait of the calls that
/// queue behind the one that selects. An expired selection keeps nothing.
///
/// It is well below the 30 s after which the hosts end a request. A call that the host
/// drops gives no warning and is not counted, and then nobody would see a silent registry.
pub(super) const DISCOVERY_BUDGET: Duration = Duration::from_secs(10);

/// A call without an answer: what the caller gets, and how the call is counted.
#[domain_model]
struct Failure {
    error: Box<CanonicalError>,
    outcome: Outcome,
}

impl Failure {
    fn new(outcome: Outcome, error: CanonicalError) -> Self {
        Self {
            error: Box::new(error),
            outcome,
        }
    }
}

/// The throttle of each kind of warning. One kind must not hide another.
#[domain_model]
struct Warnings {
    no_plugin: ThrottledLog,
    plugin_timeout: ThrottledLog,
    plugin_unavailable: ThrottledLog,
    plugin_error: ThrottledLog,
    plugin_panic: ThrottledLog,
    invalid_answer: ThrottledLog,
}

impl Warnings {
    fn new() -> Self {
        let throttle = || ThrottledLog::new(WARNING_THROTTLE);
        Self {
            no_plugin: throttle(),
            plugin_timeout: throttle(),
            plugin_unavailable: throttle(),
            plugin_error: throttle(),
            plugin_panic: throttle(),
            invalid_answer: throttle(),
        }
    }

    /// Whether a warning about `outcome` is due now. There is none about an
    /// answer, about a request that the caller got wrong, and about a viewer whom the
    /// plugin refused.
    fn due(&self, outcome: Outcome) -> bool {
        match outcome {
            Outcome::Answered
            | Outcome::InvalidRequest
            | Outcome::Denied
            | Outcome::ViewerUnauthenticated => false,
            Outcome::NoPlugin => self.no_plugin.should_log(),
            Outcome::PluginTimeout => self.plugin_timeout.should_log(),
            Outcome::PluginUnavailable => self.plugin_unavailable.should_log(),
            Outcome::PluginError => self.plugin_error.should_log(),
            Outcome::PluginPanic => self.plugin_panic.should_log(),
            Outcome::InvalidAnswer => self.invalid_answer.should_log(),
        }
    }
}

/// The plugin that answers the calls of the resolver.
///
/// It is selected once, by its vendor and priority. A call waits for it only for a
/// limited time and survives its panic. An error of the plugin becomes one of the
/// documented categories with a fixed text, and an answer that breaks the contract is
/// refused. Nobody repairs an answer.
///
/// Logs have the operation, the outcome, a reason and the vendor, but no id of a user
/// and no name.
#[domain_model]
pub struct SelectedPlugin {
    hub: Arc<ClientHub>,
    vendor: String,
    plugin_timeout: Duration,
    metrics: Arc<dyn ResolverMetrics>,
    /// Whether every plugin of the process has had its `init`.
    plugins_bound: AtomicBool,
    selector: GtsPluginSelector,
    warnings: Warnings,
}

impl SelectedPlugin {
    /// The plugin of `vendor`, with `plugin_timeout` for each call of it. There is
    /// none before [`Self::plugins_are_bound`]. Then it is selected with the first
    /// call.
    #[must_use]
    pub fn new(
        hub: Arc<ClientHub>,
        vendor: String,
        plugin_timeout: Duration,
        metrics: Arc<dyn ResolverMetrics>,
    ) -> Self {
        Self {
            hub,
            vendor,
            plugin_timeout,
            metrics,
            plugins_bound: AtomicBool::new(false),
            selector: GtsPluginSelector::new(),
            warnings: Warnings::new(),
        }
    }

    /// Says that every plugin of the process has had its `init`. The selection is
    /// kept, so an earlier one could keep the wrong plugin of the vendor.
    pub fn plugins_are_bound(&self) {
        self.plugins_bound.store(true, Ordering::Release);
    }

    /// Runs `call` with the plugin and records how it ended.
    ///
    /// `request` is the check of the request: the plugin does not see one that is
    /// refused. `check` looks at the answer and gives a fixed code for what is wrong
    /// with it.
    ///
    /// # Errors
    ///
    /// The one of `request`. `ServiceUnavailable` without a plugin and for one that is
    /// too slow. An error of the plugin, normalized. `Internal` for a panic, and for an
    /// answer that `check` refuses.
    pub async fn call<T, Fut>(
        &self,
        operation: Operation,
        request: Result<(), CanonicalError>,
        call: impl FnOnce(Arc<dyn IdentityResolverPluginBackend>) -> Fut,
        check: impl FnOnce(&T) -> Result<(), &'static str>,
    ) -> Result<T, CanonicalError>
    where
        Fut: Future<Output = Result<T, CanonicalError>>,
    {
        let started = Instant::now();
        let answered = async {
            request.map_err(|err| Failure::new(Outcome::InvalidRequest, err))?;
            let plugin = self.select_plugin().await.map_err(|err| {
                let reason = err.reason();
                self.failed(operation, Outcome::NoPlugin, reason, err.into_canonical())
            })?;
            let answer = self.contained(operation, call(plugin)).await?;
            check(&answer).map_err(|fault| {
                self.failed(operation, Outcome::InvalidAnswer, fault, invalid_answer())
            })?;
            Ok(answer)
        };
        let (result, outcome) = match answered.await {
            Ok(answer) => (Ok(answer), Outcome::Answered),
            Err(Failure { error, outcome }) => (Err(*error), outcome),
        };
        self.metrics
            .record_call(operation, outcome, started.elapsed());
        result
    }

    /// Runs one call of the plugin. It ends after the time limit, and a panic
    /// stays in it.
    async fn contained<T>(
        &self,
        operation: Operation,
        call: impl Future<Output = Result<T, CanonicalError>>,
    ) -> Result<T, Failure> {
        let ((outcome, error), reason) = match call_contained(self.plugin_timeout, call).await {
            Ok(Ok(answer)) => return Ok(answer),
            // The title is the fixed name of the category.
            Ok(Err(err)) => (normalize_plugin_error(&err), err.title()),
            Err(failure) => (no_result(failure), "no result"),
        };
        Err(self.failed(operation, outcome, reason, error))
    }

    /// A call without an answer, with a warning if one is due. `reason` is one of
    /// our own words and no text of a plugin or of the registry.
    fn failed(
        &self,
        operation: Operation,
        outcome: Outcome,
        reason: &'static str,
        error: CanonicalError,
    ) -> Failure {
        if self.warnings.due(outcome) {
            tracing::warn!(
                operation = operation.as_label(),
                vendor = %self.vendor,
                outcome = outcome.as_label(),
                reason,
                "identity_resolver: a call has no answer"
            );
        }
        Failure::new(outcome, error)
    }

    async fn select_plugin(&self) -> Result<Arc<dyn IdentityResolverPluginBackend>, DomainError> {
        if !self.plugins_bound.load(Ordering::Acquire) {
            return Err(DomainError::StartingUp);
        }
        let gts_id = self
            .selector
            .get_or_init_with_timeout(
                DISCOVERY_BUDGET,
                || self.find_plugin(),
                |_| DomainError::RegistryUnavailable,
            )
            .await?;
        self.hub
            .try_get_scoped::<dyn IdentityResolverPluginBackend>(&ClientScope::gts_id(&gts_id))
            .ok_or_else(|| DomainError::PluginNotBound {
                gts_id: gts_id.to_string(),
            })
    }

    /// Finds the instance to use in the types registry. The registry keeps the
    /// instances of earlier starts, so only an instance whose plugin runs in
    /// this process counts.
    async fn find_plugin(&self) -> Result<String, DomainError> {
        let registry = self
            .hub
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|_| DomainError::RegistryUnavailable)?;
        let plugin_type = <IdentityResolverPluginSpecV1 as gts::GtsSchema>::TYPE_ID;
        let pattern =
            GtsIdPattern::try_new(plugin_type).map_err(|_| DomainError::RegistryFailed)?;
        let instances = registry
            .list_instances(
                &PlatformSecurityContext::outbound_marker(),
                ListEntitiesRequest::matching(pattern),
            )
            .await
            .map_err(|err| {
                if is_discovery_outage(&err) {
                    DomainError::RegistryUnavailable
                } else {
                    DomainError::RegistryFailed
                }
            })?;
        let gts_id = choose_registered_plugin_instance::<
            IdentityResolverPluginSpecV1,
            dyn IdentityResolverPluginBackend,
        >(
            &self.hub,
            &self.vendor,
            instances
                .iter()
                .map(|instance| (instance.id.as_ref(), instance.content.as_ref())),
        )?;
        tracing::info!(
            plugin_gts_id = %gts_id,
            vendor = %self.vendor,
            "identity_resolver: selected the plugin"
        );
        Ok(gts_id)
    }
}

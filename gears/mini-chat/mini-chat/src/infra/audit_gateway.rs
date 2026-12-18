use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mini_chat_sdk::{MiniChatAuditPluginClientV1, MiniChatAuditPluginSpecV1};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::plugins::{ChoosePluginError, GtsPluginSelector, choose_registered_plugin_instance};
use toolkit_security::PlatformSecurityContext;
use tracing::warn;
use types_registry_sdk::{
    GtsIdPattern, ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
};

use super::plugin_discovery::{DISCOVERY_BUDGET, listed_for_vendor, logged_cause};

/// Outcome of an instance lookup that must not be cached by the selector.
enum ResolveError {
    /// No audit plugin instance is registered (yet).
    NoPlugin,
    Failed(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for ResolveError {
    fn from(e: E) -> Self {
        Self::Failed(e.into())
    }
}

/// Where the audit plugin instance id comes from.
enum InstanceLookup {
    /// GTS types-registry, filtered by vendor.
    Registry,
    /// Fixed answer for unit tests; `None` means "no plugin registered".
    #[cfg(test)]
    Fixed(Box<dyn Fn() -> Option<String> + Send + Sync>),
}

/// Resolves and dispatches to the registered audit plugin instance.
///
/// The instance id is resolved via GTS types-registry on first use and
/// cached once found. "No plugin registered" is not cached: every delivery
/// looks again, so a plugin registered later is picked up.
/// Used exclusively by `AuditEventHandler` in the outbox layer.
pub struct AuditGateway {
    hub: Arc<ClientHub>,
    vendor: String,
    selector: GtsPluginSelector,
    lookup: InstanceLookup,
    /// Set after the "no audit plugin" warning, cleared once a plugin is
    /// found, so the steady no-plugin state logs once.
    no_plugin_warned: AtomicBool,
}

impl AuditGateway {
    pub(crate) fn new(hub: Arc<ClientHub>, vendor: String) -> Self {
        Self::with_parts(
            hub,
            vendor,
            GtsPluginSelector::new(),
            InstanceLookup::Registry,
        )
    }

    fn with_parts(
        hub: Arc<ClientHub>,
        vendor: String,
        selector: GtsPluginSelector,
        lookup: InstanceLookup,
    ) -> Self {
        Self {
            hub,
            vendor,
            selector,
            lookup,
            no_plugin_warned: AtomicBool::new(false),
        }
    }

    /// Create a no-op gateway for tests: no plugin is ever registered, so
    /// `get_plugin()` returns `Ok(None)` without touching types-registry.
    #[cfg(test)]
    pub(crate) fn noop() -> Arc<Self> {
        Self::with_lookup(Arc::new(ClientHub::new()), || None)
    }

    /// Create a gateway whose instance lookup is `lookup` (`None` = no plugin
    /// registered) and whose clients come from `hub` — for unit tests.
    #[cfg(test)]
    pub(crate) fn with_lookup(
        hub: Arc<ClientHub>,
        lookup: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self::with_parts(
            hub,
            String::new(),
            GtsPluginSelector::new(),
            InstanceLookup::Fixed(Box::new(lookup)),
        ))
    }

    /// Create a gateway pre-loaded with a concrete plugin instance — for unit tests.
    ///
    /// The supplied plugin is registered in a fresh `ClientHub` under a
    /// fixed synthetic instance ID.  The selector is pre-cached so
    /// `get_plugin()` returns the plugin immediately without any
    /// types-registry round-trip.
    #[cfg(test)]
    pub(crate) fn from_plugin(plugin: Arc<dyn MiniChatAuditPluginClientV1>) -> Arc<Self> {
        const MOCK_INSTANCE_ID: &str = "test.audit.plugin.v1~test._.mock.v1";
        let hub = Arc::new(ClientHub::new());
        hub.register_scoped::<dyn MiniChatAuditPluginClientV1>(
            ClientScope::gts_id(MOCK_INSTANCE_ID),
            plugin,
        );
        Self::new_preconfigured(
            hub,
            String::new(),
            GtsPluginSelector::pre_cached(MOCK_INSTANCE_ID.to_owned()),
        )
    }

    /// Create a gateway with explicit fields — for tests that pre-warm the
    /// selector and register the plugin directly in the hub.
    #[cfg(test)]
    pub(crate) fn new_preconfigured(
        hub: Arc<ClientHub>,
        vendor: String,
        selector: GtsPluginSelector,
    ) -> Arc<Self> {
        Arc::new(Self::with_parts(
            hub,
            vendor,
            selector,
            InstanceLookup::Registry,
        ))
    }

    /// Resolve the audit plugin client.
    ///
    /// - `Ok(Some(plugin))` — plugin resolved and ready.
    /// - `Ok(None)` — no audit plugin is registered; audit is optional, caller should skip.
    /// - `Err(e)` — transient failure, including an instance that is
    ///   registered in types-registry but whose client is not (yet) in
    ///   `ClientHub`; caller should retry.
    // cancel-safe: dropping the future mid-discovery releases the selector's
    // lock with nothing cached; dropped mid-reset, it can leave the stale id,
    // which the next call checks against the hub again. The warned flag only
    // decides whether a warning is logged.
    pub(crate) async fn get_plugin(
        &self,
    ) -> Result<Option<Arc<dyn MiniChatAuditPluginClientV1>>, anyhow::Error> {
        let instance_id = match self
            .selector
            .get_or_init_with_timeout(
                DISCOVERY_BUDGET,
                || self.resolve_audit_plugin(),
                |message| ResolveError::Failed(anyhow::anyhow!(message)),
            )
            .await
        {
            Ok(id) => id,
            Err(ResolveError::NoPlugin) => {
                if !self.no_plugin_warned.swap(true, Ordering::Relaxed) {
                    warn!(
                        vendor = %self.vendor,
                        "no mini-chat audit plugin registered; audit events will be dropped"
                    );
                }
                return Ok(None);
            }
            Err(ResolveError::Failed(e)) => return Err(e),
        };
        self.no_plugin_warned.store(false, Ordering::Relaxed);

        let scope = ClientScope::gts_id(instance_id.as_ref());
        if let Some(client) = self
            .hub
            .try_get_scoped::<dyn MiniChatAuditPluginClientV1>(&scope)
        {
            return Ok(Some(client));
        }

        // The instance may belong to a plugin that has not registered its
        // client yet, or may have been replaced: look it up again next time.
        self.selector.reset().await;
        Err(anyhow::anyhow!(
            "audit plugin instance '{instance_id}' has no client in ClientHub"
        ))
    }

    async fn resolve_audit_plugin(&self) -> Result<String, ResolveError> {
        match &self.lookup {
            InstanceLookup::Registry => {}
            #[cfg(test)]
            InstanceLookup::Fixed(lookup) => return lookup().ok_or(ResolveError::NoPlugin),
        }

        // Plugin discovery serves no caller: it reads on the platform plane.
        let registry = self.hub.get::<dyn PlatformTypesRegistryApi>()?;
        let pattern = GtsIdPattern::try_new(MiniChatAuditPluginSpecV1::gts_type_id().as_ref())?;
        let instances = registry
            .list_instances(
                &PlatformSecurityContext::outbound_marker(),
                ListEntitiesRequest::matching(pattern),
            )
            .await
            .map_err(|e| anyhow::anyhow!("audit plugin discovery: {}", logged_cause(&e)))?;
        let listed = || {
            instances
                .iter()
                .map(|instance| (instance.id.as_ref(), instance.content.as_ref()))
        };

        // A shared registry lists other hosts' instances: only an instance
        // whose client is bound in this process is a candidate.
        match choose_registered_plugin_instance::<
            MiniChatAuditPluginSpecV1,
            dyn MiniChatAuditPluginClientV1,
        >(&self.hub, &self.vendor, listed())
        {
            Ok(gts_id) => Ok(gts_id),
            Err(ChoosePluginError::PluginNotFound { .. }) => {
                match listed_for_vendor::<MiniChatAuditPluginSpecV1>(&self.vendor, listed()) {
                    // Listed for the vendor but not bound here (yet): retry.
                    Some(gts_id) => Err(ResolveError::Failed(anyhow::anyhow!(
                        "audit plugin instance '{gts_id}' has no client in this process yet"
                    ))),
                    None => Err(ResolveError::NoPlugin),
                }
            }
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::atomic::AtomicU32;

    use async_trait::async_trait;
    use mini_chat_sdk::{
        MiniChatAuditPluginError, TurnAuditEvent, TurnDeleteAuditEvent, TurnEditAuditEvent,
        TurnRetryAuditEvent,
    };

    use super::*;

    struct NoopPlugin;

    #[async_trait]
    impl MiniChatAuditPluginClientV1 for NoopPlugin {
        async fn emit_turn_audit(&self, _: TurnAuditEvent) -> Result<(), MiniChatAuditPluginError> {
            Ok(())
        }
        async fn emit_turn_retry_audit(
            &self,
            _: TurnRetryAuditEvent,
        ) -> Result<(), MiniChatAuditPluginError> {
            Ok(())
        }
        async fn emit_turn_edit_audit(
            &self,
            _: TurnEditAuditEvent,
        ) -> Result<(), MiniChatAuditPluginError> {
            Ok(())
        }
        async fn emit_turn_delete_audit(
            &self,
            _: TurnDeleteAuditEvent,
        ) -> Result<(), MiniChatAuditPluginError> {
            Ok(())
        }
    }

    const INSTANCE_ID: &str = "test.audit.plugin.v1~test._.late.v1";

    #[tokio::test]
    async fn no_plugin_is_not_cached_and_late_plugin_is_used() {
        let hub = Arc::new(ClientHub::new());
        let registered = Arc::new(AtomicBool::new(false));
        let lookups = Arc::new(AtomicU32::new(0));
        let gateway = {
            let registered = Arc::clone(&registered);
            let lookups = Arc::clone(&lookups);
            AuditGateway::with_lookup(Arc::clone(&hub), move || {
                lookups.fetch_add(1, Ordering::SeqCst);
                registered
                    .load(Ordering::SeqCst)
                    .then(|| INSTANCE_ID.to_owned())
            })
        };

        assert!(gateway.get_plugin().await.unwrap().is_none());
        assert!(gateway.get_plugin().await.unwrap().is_none());
        assert_eq!(
            lookups.load(Ordering::SeqCst),
            2,
            "none must be re-resolved"
        );

        hub.register_scoped::<dyn MiniChatAuditPluginClientV1>(
            ClientScope::gts_id(INSTANCE_ID),
            Arc::new(NoopPlugin),
        );
        registered.store(true, Ordering::SeqCst);

        assert!(gateway.get_plugin().await.unwrap().is_some());
        assert!(gateway.get_plugin().await.unwrap().is_some());
        assert_eq!(
            lookups.load(Ordering::SeqCst),
            3,
            "a found instance is cached"
        );
    }

    #[tokio::test]
    async fn instance_without_client_is_an_error_and_re_resolved() {
        let hub = Arc::new(ClientHub::new());
        let lookups = Arc::new(AtomicU32::new(0));
        let gateway = {
            let lookups = Arc::clone(&lookups);
            AuditGateway::with_lookup(Arc::clone(&hub), move || {
                lookups.fetch_add(1, Ordering::SeqCst);
                Some(INSTANCE_ID.to_owned())
            })
        };

        assert!(gateway.get_plugin().await.is_err());
        assert!(gateway.get_plugin().await.is_err());
        assert_eq!(lookups.load(Ordering::SeqCst), 2);

        hub.register_scoped::<dyn MiniChatAuditPluginClientV1>(
            ClientScope::gts_id(INSTANCE_ID),
            Arc::new(NoopPlugin),
        );
        assert!(gateway.get_plugin().await.unwrap().is_some());
    }

    use std::time::Duration;

    use toolkit_canonical_errors::CanonicalError;
    use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};

    /// A registry listing one audit plugin instance per `(suffix, vendor,
    /// priority)`, installed in `hub`; the instance ids in that order.
    fn registry_with(
        hub: &ClientHub,
        instances: &[(&str, &str, i16)],
    ) -> (Arc<MockTypesRegistry>, Vec<String>) {
        let registry = Arc::new(MockTypesRegistry::new());
        let mut ids = Vec::new();
        for (suffix, vendor, priority) in instances {
            let (id, document) =
                toolkit::gts::PluginV1::<MiniChatAuditPluginSpecV1>::build_registration(
                    suffix, *vendor, *priority,
                )
                .expect("a plugin instance");
            registry.seed(id.as_ref(), document);
            ids.push(id.as_ref().to_owned());
        }
        registry.install(hub);
        (registry, ids)
    }

    fn bind(hub: &ClientHub, instance_id: &str) -> Arc<dyn MiniChatAuditPluginClientV1> {
        let plugin: Arc<dyn MiniChatAuditPluginClientV1> = Arc::new(NoopPlugin);
        hub.register_scoped::<dyn MiniChatAuditPluginClientV1>(
            ClientScope::gts_id(instance_id),
            Arc::clone(&plugin),
        );
        plugin
    }

    #[tokio::test]
    async fn the_plugin_is_discovered_on_the_platform_plane() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.audit.v1", "acme", 10)]);
        bind(&hub, &ids[0]);
        let gateway = AuditGateway::new(hub, "acme".to_owned());

        assert!(gateway.get_plugin().await.unwrap().is_some());

        assert!(registry.platform_calls(Call::List) > 0);
        assert!(
            registry.caller_contexts(Call::List).is_empty(),
            "discovery serves no caller"
        );
    }

    #[tokio::test]
    async fn an_instance_without_a_client_in_this_process_is_not_chosen() {
        // The preferred instance is another host's: only the bound one serves.
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(
            &hub,
            &[
                ("acme.test._.elsewhere.v1", "acme", 0),
                ("acme.test._.here.v1", "acme", 50),
            ],
        );
        let here = bind(&hub, &ids[1]);
        let gateway = AuditGateway::new(hub, "acme".to_owned());

        let chosen = gateway
            .get_plugin()
            .await
            .unwrap()
            .expect("the bound plugin");
        assert!(Arc::ptr_eq(&chosen, &here));

        let lists = registry.platform_calls(Call::List);
        let again = gateway
            .get_plugin()
            .await
            .unwrap()
            .expect("the bound plugin");
        assert!(Arc::ptr_eq(&again, &here));
        assert_eq!(
            registry.platform_calls(Call::List),
            lists,
            "the choice is cached"
        );
    }

    #[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.core.types_registry.entity.v1~"))]
    struct RegistryError;

    #[tokio::test]
    async fn a_refusal_of_the_platform_is_retried_without_the_registry_text() {
        for refusal in [
            CanonicalError::unauthenticated()
                .with_reason("TOKEN_EXPIRED")
                .create(),
            RegistryError::permission_denied()
                .with_reason("NOT_PLATFORM")
                .create(),
        ] {
            let mut problem = toolkit_canonical_errors::Problem::from(refusal);
            "token tok-123 expired".clone_into(&mut problem.detail);
            let refusal = CanonicalError::try_from(problem).expect("still canonical");
            let hub = Arc::new(ClientHub::new());
            let (registry, ids) = registry_with(&hub, &[("acme.test._.audit.v1", "acme", 10)]);
            bind(&hub, &ids[0]);
            registry.inject(Fault::on(Call::List).first(1).fail(refusal));
            let gateway = AuditGateway::new(hub, "acme".to_owned());

            // The handler logs this error on every attempt.
            let error = gateway.get_plugin().await.err().expect("a refusal");
            assert!(!format!("{error:#}").contains("tok-123"), "{error:#}");
            assert!(gateway.get_plugin().await.unwrap().is_some(), "retried");
        }
    }

    #[tokio::test]
    async fn a_listed_instance_without_a_client_is_an_error_and_re_resolved() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.late.v1", "acme", 10)]);
        let gateway = AuditGateway::new(Arc::clone(&hub), "acme".to_owned());

        assert!(gateway.get_plugin().await.is_err());
        assert!(gateway.get_plugin().await.is_err());
        assert_eq!(registry.platform_calls(Call::List), 2, "not cached");

        bind(&hub, &ids[0]);
        assert!(gateway.get_plugin().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn registry_without_instances_yields_no_plugin_and_is_not_cached() {
        let hub = Arc::new(ClientHub::new());
        let (registry, _) = registry_with(&hub, &[("other.test._.audit.v1", "other", 10)]);
        let gateway = AuditGateway::new(hub, "acme".to_owned());

        // PluginNotFound maps to Ok(None), not an error.
        assert!(gateway.get_plugin().await.unwrap().is_none());
        assert!(gateway.get_plugin().await.unwrap().is_none());
        assert_eq!(
            registry.platform_calls(Call::List),
            2,
            "no-plugin must be re-resolved"
        );
    }

    #[tokio::test]
    async fn a_failed_listing_is_an_error_and_not_cached() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.audit.v1", "acme", 10)]);
        bind(&hub, &ids[0]);
        registry.inject(
            Fault::on(Call::List)
                .first(1)
                .fail(CanonicalError::service_unavailable().create()),
        );
        let gateway = AuditGateway::new(hub, "acme".to_owned());

        assert!(gateway.get_plugin().await.is_err());
        assert!(gateway.get_plugin().await.unwrap().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_that_does_not_finish_in_its_budget_is_an_error() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.audit.v1", "acme", 10)]);
        bind(&hub, &ids[0]);
        registry.inject(
            Fault::on(Call::List)
                .first(1)
                .delay(DISCOVERY_BUDGET + Duration::from_secs(1)),
        );
        let gateway = AuditGateway::new(hub, "acme".to_owned());

        assert!(gateway.get_plugin().await.is_err());
        assert!(gateway.get_plugin().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn registry_missing_from_hub_is_an_error() {
        let gateway = AuditGateway::new(Arc::new(ClientHub::new()), "acme".to_owned());
        assert!(gateway.get_plugin().await.is_err());
    }
}

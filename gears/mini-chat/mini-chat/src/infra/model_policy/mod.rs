use std::sync::Arc;

use async_trait::async_trait;
use mini_chat_sdk::{
    MiniChatModelPolicyPluginClientV1, MiniChatModelPolicyPluginSpecV1, PolicySnapshot,
};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::plugins::{
    ChoosePluginError, GtsPluginSelector, choose_registered_plugin_instance, is_discovery_outage,
};
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    GtsIdPattern, ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
};
use uuid::Uuid;

use super::plugin_discovery::{DISCOVERY_BUDGET, listed_for_vendor, logged_cause};

/// Why the policy plugin could not be discovered. Not cached: the next call
/// looks again.
#[derive(Debug)]
enum DiscoveryError {
    /// A types-registry outage, the discovery budget spent, or the chosen
    /// instance not bound in this process yet: retryable.
    Unavailable(String),
    /// Anything else (a refused platform credential, a malformed reply, no
    /// instance for the vendor): a fault.
    Failed(anyhow::Error),
}

impl From<DiscoveryError> for DomainError {
    fn from(error: DiscoveryError) -> Self {
        match error {
            DiscoveryError::Unavailable(message) => Self::DependencyUnavailable { message },
            DiscoveryError::Failed(e) => Self::internal(e.to_string()),
        }
    }
}

use mini_chat_sdk::UserLimits;

use crate::domain::error::DomainError;
use crate::domain::models::ResolvedModel;
use crate::domain::repos::{ModelResolver, PolicySnapshotProvider, UserLimitsProvider};

/// Resolves model IDs by querying the policy plugin discovered via GTS.
pub struct ModelPolicyGateway {
    hub: Arc<ClientHub>,
    vendor: String,
    policy_selector: GtsPluginSelector,
}

impl ModelPolicyGateway {
    pub(crate) fn new(hub: Arc<ClientHub>, vendor: String) -> Self {
        Self {
            hub,
            vendor,
            policy_selector: GtsPluginSelector::new(),
        }
    }

    /// Lazily resolve the policy plugin from `ClientHub`.
    pub(crate) async fn get_policy_plugin(
        &self,
    ) -> Result<Arc<dyn MiniChatModelPolicyPluginClientV1>, DomainError> {
        let instance_id = self
            .policy_selector
            .get_or_init_with_timeout(
                DISCOVERY_BUDGET,
                || self.resolve_policy_plugin(),
                DiscoveryError::Unavailable,
            )
            .await
            .map_err(DomainError::from)?;

        let scope = ClientScope::gts_id(instance_id.as_ref());
        self.hub
            .try_get_scoped::<dyn MiniChatModelPolicyPluginClientV1>(&scope)
            .ok_or_else(|| {
                DomainError::internal(format!(
                    "Policy plugin client not registered: {instance_id}"
                ))
            })
    }

    /// Fetch the current policy snapshot for a user.
    async fn current_snapshot(&self, user_id: Uuid) -> Result<PolicySnapshot, DomainError> {
        let plugin = self.get_policy_plugin().await?;
        let version_info = plugin
            .get_current_policy_version(user_id)
            .await
            .map_err(|e| DomainError::internal(e.to_string()))?;
        plugin
            .get_policy_snapshot(user_id, version_info.policy_version)
            .await
            .map_err(|e| DomainError::internal(e.to_string()))
    }

    /// Resolve the policy plugin instance from types-registry.
    ///
    /// Plugin discovery serves no caller, so it reads on the platform plane;
    /// a shared registry lists other hosts' instances, so only an instance
    /// whose client is bound in this process is chosen. A failure is not
    /// cached: the next call looks again.
    async fn resolve_policy_plugin(&self) -> Result<String, DiscoveryError> {
        let fault = |e: anyhow::Error| DiscoveryError::Failed(e);
        let registry = self
            .hub
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| fault(e.into()))?;
        let pattern =
            GtsIdPattern::try_new(MiniChatModelPolicyPluginSpecV1::gts_type_id().as_ref())
                .map_err(|e| fault(e.into()))?;
        let instances = registry
            .list_instances(
                &PlatformSecurityContext::outbound_marker(),
                ListEntitiesRequest::matching(pattern),
            )
            .await
            .map_err(|e| {
                if is_discovery_outage(&e) {
                    DiscoveryError::Unavailable(format!("policy plugin discovery: {e}"))
                } else {
                    fault(anyhow::anyhow!(
                        "policy plugin discovery: {}",
                        logged_cause(&e)
                    ))
                }
            })?;
        let listed = || {
            instances
                .iter()
                .map(|instance| (instance.id.as_ref(), instance.content.as_ref()))
        };

        match choose_registered_plugin_instance::<
            MiniChatModelPolicyPluginSpecV1,
            dyn MiniChatModelPolicyPluginClientV1,
        >(&self.hub, &self.vendor, listed())
        {
            Ok(gts_id) => Ok(gts_id),
            Err(not_found @ ChoosePluginError::PluginNotFound { .. }) => {
                match listed_for_vendor::<MiniChatModelPolicyPluginSpecV1>(&self.vendor, listed()) {
                    Some(gts_id) => Err(DiscoveryError::Unavailable(format!(
                        "policy plugin instance '{gts_id}' has no client in this process yet"
                    ))),
                    None => Err(fault(not_found.into())),
                }
            }
            Err(e) => Err(fault(e.into())),
        }
    }
}

#[async_trait]
impl ModelResolver for ModelPolicyGateway {
    async fn resolve_model(
        &self,
        user_id: Uuid,
        model: Option<String>,
    ) -> Result<ResolvedModel, DomainError> {
        let snapshot = self.current_snapshot(user_id).await?;

        match model {
            None => {
                // Find default model (prefer is_default + enabled, else first enabled)
                let default = snapshot
                    .model_catalog
                    .iter()
                    .find(|m| m.preference.as_ref().is_some_and(|p| p.is_default) && m.enabled)
                    .or_else(|| snapshot.model_catalog.iter().find(|m| m.enabled));

                match default {
                    Some(entry) => Ok(ResolvedModel::from(entry)),
                    None => Err(DomainError::invalid_model("no models available in catalog")),
                }
            }
            Some(model) if model.is_empty() => {
                Err(DomainError::invalid_model("model must not be empty"))
            }
            Some(model) => {
                let entry = snapshot
                    .model_catalog
                    .iter()
                    .find(|m| m.id == model && m.enabled);

                match entry {
                    Some(e) => Ok(ResolvedModel::from(e)),
                    None => Err(DomainError::invalid_model(&model)),
                }
            }
        }
    }

    async fn resolve_chat_model(
        &self,
        user_id: Uuid,
        model_id: &str,
    ) -> Result<ResolvedModel, DomainError> {
        let snapshot = self.current_snapshot(user_id).await?;
        snapshot
            .model_catalog
            .iter()
            .find(|m| m.id == model_id)
            .map(ResolvedModel::from)
            .ok_or_else(|| DomainError::invalid_model(model_id))
    }

    async fn list_visible_models(&self, user_id: Uuid) -> Result<Vec<ResolvedModel>, DomainError> {
        let snapshot = self.current_snapshot(user_id).await?;

        Ok(snapshot
            .model_catalog
            .iter()
            .filter(|m| m.enabled)
            .map(ResolvedModel::from)
            .collect())
    }

    async fn get_visible_model(
        &self,
        user_id: Uuid,
        model_id: &str,
    ) -> Result<ResolvedModel, DomainError> {
        let snapshot = self.current_snapshot(user_id).await?;

        snapshot
            .model_catalog
            .iter()
            .find(|m| m.id == model_id && m.enabled)
            .map(ResolvedModel::from)
            .ok_or_else(|| DomainError::model_not_found(model_id))
    }

    async fn get_kill_switches(
        &self,
        user_id: Uuid,
    ) -> Result<mini_chat_sdk::KillSwitches, DomainError> {
        let snapshot = self.current_snapshot(user_id).await?;
        Ok(snapshot.kill_switches)
    }
}

#[async_trait]
impl PolicySnapshotProvider for ModelPolicyGateway {
    async fn get_snapshot(
        &self,
        user_id: Uuid,
        policy_version: u64,
    ) -> Result<PolicySnapshot, DomainError> {
        let plugin = self.get_policy_plugin().await?;
        plugin
            .get_policy_snapshot(user_id, policy_version)
            .await
            .map_err(|e| DomainError::internal(e.to_string()))
    }

    async fn get_current_version(&self, user_id: Uuid) -> Result<u64, DomainError> {
        let plugin = self.get_policy_plugin().await?;
        let info = plugin
            .get_current_policy_version(user_id)
            .await
            .map_err(|e| DomainError::internal(e.to_string()))?;
        Ok(info.policy_version)
    }
}

#[async_trait]
impl UserLimitsProvider for ModelPolicyGateway {
    async fn get_limits(
        &self,
        user_id: Uuid,
        policy_version: u64,
    ) -> Result<UserLimits, DomainError> {
        let plugin = self.get_policy_plugin().await?;
        plugin
            .get_user_limits(user_id, policy_version)
            .await
            .map_err(|e| DomainError::internal(e.to_string()))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use mini_chat_sdk::{
        KillSwitches, MiniChatModelPolicyPluginError, ModelTier, PolicyVersionInfo, PublishError,
        UsageEvent,
    };

    use super::*;
    use crate::domain::service::test_helpers::{TestCatalogEntryParams, test_catalog_entry};

    const INSTANCE_ID: &str = "test.model_policy.plugin.v1~test._.mock.v1";

    struct SnapshotPlugin {
        snapshot: PolicySnapshot,
    }

    #[async_trait]
    impl MiniChatModelPolicyPluginClientV1 for SnapshotPlugin {
        async fn get_current_policy_version(
            &self,
            user_id: Uuid,
        ) -> Result<PolicyVersionInfo, MiniChatModelPolicyPluginError> {
            Ok(PolicyVersionInfo {
                user_id,
                policy_version: self.snapshot.policy_version,
                generated_at: time::OffsetDateTime::now_utc(),
            })
        }

        async fn get_policy_snapshot(
            &self,
            _user_id: Uuid,
            _policy_version: u64,
        ) -> Result<PolicySnapshot, MiniChatModelPolicyPluginError> {
            Ok(self.snapshot.clone())
        }

        async fn get_user_limits(
            &self,
            _user_id: Uuid,
            _policy_version: u64,
        ) -> Result<UserLimits, MiniChatModelPolicyPluginError> {
            unimplemented!("not used")
        }

        async fn publish_usage(&self, _payload: UsageEvent) -> Result<(), PublishError> {
            unimplemented!("not used")
        }
    }

    fn entry(model_id: &str, enabled: bool) -> mini_chat_sdk::ModelCatalogEntry {
        test_catalog_entry(TestCatalogEntryParams {
            model_id: model_id.to_owned(),
            provider_model_id: format!("provider-{model_id}"),
            display_name: model_id.to_owned(),
            tier: ModelTier::Standard,
            enabled,
            is_default: false,
            input_tokens_credit_multiplier_micro: 1_000_000,
            output_tokens_credit_multiplier_micro: 1_000_000,
            multimodal_capabilities: vec![],
            context_window: 128_000,
            max_output_tokens: 4096,
            description: String::new(),
            provider_display_name: String::new(),
            multiplier_display: "1x".to_owned(),
            provider_id: "openai".to_owned(),
        })
    }

    async fn gateway(catalog: Vec<mini_chat_sdk::ModelCatalogEntry>) -> ModelPolicyGateway {
        let hub = Arc::new(ClientHub::new());
        hub.register_scoped::<dyn MiniChatModelPolicyPluginClientV1>(
            ClientScope::gts_id(INSTANCE_ID),
            Arc::new(SnapshotPlugin {
                snapshot: PolicySnapshot {
                    user_id: Uuid::nil(),
                    policy_version: 1,
                    model_catalog: catalog,
                    kill_switches: KillSwitches::default(),
                },
            }),
        );
        let policy_selector = GtsPluginSelector::new();
        policy_selector
            .get_or_init(|| async { Ok::<_, anyhow::Error>(INSTANCE_ID.to_owned()) })
            .await
            .expect("pre-warm selector");
        ModelPolicyGateway {
            hub,
            vendor: String::new(),
            policy_selector,
        }
    }

    #[tokio::test]
    async fn resolve_chat_model_returns_globally_disabled_model() {
        let gw = gateway(vec![entry("gpt-5.2", true), entry("gpt-old", false)]).await;

        let resolved = gw
            .resolve_chat_model(Uuid::new_v4(), "gpt-old")
            .await
            .expect("a chat keeps its model after the model is disabled");
        assert_eq!(resolved.model_id, "gpt-old");
    }

    #[tokio::test]
    async fn resolve_chat_model_rejects_id_missing_from_catalog() {
        let gw = gateway(vec![entry("gpt-5.2", true)]).await;

        let err = gw
            .resolve_chat_model(Uuid::new_v4(), "gpt-gone")
            .await
            .expect_err("unknown model id must be rejected");
        assert!(
            matches!(&err, DomainError::InvalidModel { model } if model == "gpt-gone"),
            "expected InvalidModel, got: {err:?}"
        );
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod discovery_tests {
    use std::time::Duration;

    use toolkit_canonical_errors::{CanonicalError, Problem};
    use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};

    use super::*;
    use crate::infra::plugins::static_model_policy::config::StaticMiniChatPolicyPluginConfig;
    use crate::infra::plugins::static_model_policy::service::Service;

    /// A registry listing one policy plugin instance per `(suffix, vendor,
    /// priority)`, installed in `hub`; the instance ids in that order.
    fn registry_with(
        hub: &ClientHub,
        instances: &[(&str, &str, i16)],
    ) -> (Arc<MockTypesRegistry>, Vec<String>) {
        let registry = Arc::new(MockTypesRegistry::new());
        let mut ids = Vec::new();
        for (suffix, vendor, priority) in instances {
            let (id, document) =
                toolkit::gts::PluginV1::<MiniChatModelPolicyPluginSpecV1>::build_registration(
                    suffix, *vendor, *priority,
                )
                .expect("a plugin instance");
            registry.seed(id.as_ref(), document);
            ids.push(id.as_ref().to_owned());
        }
        registry.install(hub);
        (registry, ids)
    }

    fn bind(hub: &ClientHub, instance_id: &str) -> Arc<dyn MiniChatModelPolicyPluginClientV1> {
        let cfg = StaticMiniChatPolicyPluginConfig::default();
        let plugin: Arc<dyn MiniChatModelPolicyPluginClientV1> = Arc::new(Service::new(
            cfg.model_catalog,
            cfg.kill_switches,
            cfg.default_standard_limits,
            cfg.default_premium_limits,
        ));
        hub.register_scoped::<dyn MiniChatModelPolicyPluginClientV1>(
            ClientScope::gts_id(instance_id),
            Arc::clone(&plugin),
        );
        plugin
    }

    #[tokio::test]
    async fn the_policy_plugin_is_discovered_on_the_platform_plane() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.policy.v1", "acme", 10)]);
        bind(&hub, &ids[0]);
        let gateway = ModelPolicyGateway::new(hub, "acme".to_owned());

        gateway.get_policy_plugin().await.expect("the plugin");

        assert!(registry.platform_calls(Call::List) > 0);
        assert!(registry.caller_contexts(Call::List).is_empty());
    }

    #[tokio::test]
    async fn an_instance_without_a_client_in_this_process_is_not_chosen() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(
            &hub,
            &[
                ("acme.test._.elsewhere.v1", "acme", 0),
                ("acme.test._.here.v1", "acme", 50),
            ],
        );
        let here = bind(&hub, &ids[1]);
        let gateway = ModelPolicyGateway::new(hub, "acme".to_owned());

        let chosen = gateway.get_policy_plugin().await.expect("the bound plugin");
        assert!(Arc::ptr_eq(&chosen, &here));

        let lists = registry.platform_calls(Call::List);
        let again = gateway.get_policy_plugin().await.expect("the bound plugin");
        assert!(Arc::ptr_eq(&again, &here));
        assert_eq!(
            registry.platform_calls(Call::List),
            lists,
            "the choice is cached"
        );
    }

    #[tokio::test]
    async fn a_listed_instance_without_a_client_is_unavailable_and_re_resolved() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.late.v1", "acme", 10)]);
        let gateway = ModelPolicyGateway::new(Arc::clone(&hub), "acme".to_owned());

        for _ in 0..2 {
            let error = gateway.get_policy_plugin().await.err().expect("not bound");
            assert!(is_unavailable(&error), "{error:?}");
        }
        assert_eq!(registry.platform_calls(Call::List), 2, "not cached");

        bind(&hub, &ids[0]);
        gateway.get_policy_plugin().await.expect("the late plugin");
    }

    #[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.core.types_registry.entity.v1~"))]
    struct RegistryError;

    fn is_unavailable(error: &DomainError) -> bool {
        matches!(error, DomainError::DependencyUnavailable { .. })
    }

    fn is_internal(error: &DomainError) -> bool {
        matches!(error, DomainError::InternalError { .. })
    }

    /// `err` as it arrives over the wire, carrying the registry's own `detail`.
    fn with_upstream_detail(err: CanonicalError, detail: &str) -> CanonicalError {
        let mut problem = Problem::from(err);
        detail.clone_into(&mut problem.detail);
        CanonicalError::try_from(problem).expect("still canonical")
    }

    /// The discovery failure `fault` produces, as the gear logs it.
    async fn logged_failure(fault: CanonicalError) -> String {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.policy.v1", "acme", 10)]);
        bind(&hub, &ids[0]);
        registry.inject(Fault::on(Call::List).first(1).fail(fault));
        let gateway = ModelPolicyGateway::new(hub, "acme".to_owned());

        let error = gateway.get_policy_plugin().await.err().expect("a failure");
        let DomainError::InternalError { message } = &error else {
            panic!("expected an internal error, got {error:?}");
        };
        let message = message.clone();
        let wire = Problem::from(CanonicalError::from(error));
        assert!(
            !format!("{} {} {}", wire.title, wire.detail, wire.context).contains("10.0.0.7"),
            "{wire:?}"
        );
        message
    }

    #[tokio::test]
    async fn a_registry_that_refuses_the_platform_is_internal_without_its_text() {
        for refusal in [
            CanonicalError::unauthenticated()
                .with_reason("TOKEN_EXPIRED")
                .create(),
            RegistryError::permission_denied()
                .with_reason("NOT_PLATFORM")
                .create(),
        ] {
            let message =
                logged_failure(with_upstream_detail(refusal, "token tok-123 at 10.0.0.7")).await;
            assert!(!message.contains("tok-123"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_registry_fault_is_internal_and_keeps_its_diagnostic() {
        let message = logged_failure(
            CanonicalError::internal("store at 10.0.0.7 is corrupt".to_owned()).create(),
        )
        .await;
        assert!(
            message.contains("store at 10.0.0.7 is corrupt"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn no_instance_for_the_vendor_is_internal() {
        let hub = Arc::new(ClientHub::new());
        let _registry = registry_with(&hub, &[("other.test._.policy.v1", "other", 10)]);
        let gateway = ModelPolicyGateway::new(hub, "acme".to_owned());

        let error = gateway.get_policy_plugin().await.err().expect("no plugin");
        assert!(is_internal(&error), "{error:?}");
    }

    /// Discover over the platform REST client. Only a throttling response with
    /// a retry hint qualifies as an outage under the discovery policy.
    #[tokio::test]
    async fn remote_registry_failures_during_model_policy_discovery() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use toolkit::contract_support::runtime::config::{ClientConfig, RetryConfig};
        use types_registry_sdk::{PLATFORM_BASE_PATH, PlatformTypesRegistryApiRestClient};

        for (status, hint, expected) in [
            (StatusCode::TOO_MANY_REQUESTS, Some("7"), 503),
            (StatusCode::TOO_MANY_REQUESTS, None, 500),
            (StatusCode::GATEWAY_TIMEOUT, None, 503),
        ] {
            let called = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&called);
            let registry = Router::new().route(
                &format!("{PLATFORM_BASE_PATH}/entities"),
                axum::routing::get(move || async move {
                    seen.store(true, Ordering::Relaxed);
                    let mut headers = HeaderMap::new();
                    if let Some(seconds) = hint {
                        headers.insert(header::RETRY_AFTER, seconds.parse().unwrap());
                    }
                    (status, headers, "private gateway detail")
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let config = ClientConfig::new(format!("http://{}", listener.local_addr().unwrap()))
                .with_require_tls(false)
                .with_retry(RetryConfig::off());
            let server =
                tokio::spawn(async move { axum::serve(listener, registry).await.unwrap() });
            let hub = Arc::new(ClientHub::new());
            let client = PlatformTypesRegistryApiRestClient::new(config).unwrap();
            hub.register::<dyn PlatformTypesRegistryApi>(Arc::new(client));
            let gateway = ModelPolicyGateway::new(hub, "acme".to_owned());

            let error = gateway
                .get_policy_plugin()
                .await
                .err()
                .expect("listing failed");
            server.abort();
            assert!(
                called.load(Ordering::Relaxed),
                "expected a platform listing"
            );
            let problem = Problem::from(CanonicalError::from(error));
            assert_eq!(
                problem.status,
                Some(expected),
                "gateway {status}, hint {hint:?}: {problem:?}"
            );
            if expected == 503 {
                // Mini-chat advertises its own retry delay.
                assert_eq!(problem.context["retry_after_seconds"], 5);
            } else {
                assert!(problem.context.get("retry_after_seconds").is_none());
            }
            assert!(
                !serde_json::to_string(&problem)
                    .unwrap()
                    .contains("private gateway detail")
            );
        }
    }

    #[tokio::test]
    async fn a_registry_outage_is_unavailable_and_not_cached() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.policy.v1", "acme", 10)]);
        bind(&hub, &ids[0]);
        registry.inject(
            Fault::on(Call::List)
                .first(1)
                .fail(CanonicalError::service_unavailable().create()),
        );
        let gateway = ModelPolicyGateway::new(hub, "acme".to_owned());

        let error = gateway
            .get_policy_plugin()
            .await
            .err()
            .expect("unavailable");
        assert!(is_unavailable(&error), "{error:?}");
        gateway.get_policy_plugin().await.expect("the plugin");
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_past_its_budget_is_unavailable_and_not_cached() {
        let hub = Arc::new(ClientHub::new());
        let (registry, ids) = registry_with(&hub, &[("acme.test._.policy.v1", "acme", 10)]);
        bind(&hub, &ids[0]);
        registry.inject(
            Fault::on(Call::List)
                .first(1)
                .delay(DISCOVERY_BUDGET + Duration::from_secs(1)),
        );
        let gateway = ModelPolicyGateway::new(hub, "acme".to_owned());

        let error = gateway
            .get_policy_plugin()
            .await
            .err()
            .expect("unavailable");
        assert!(is_unavailable(&error), "{error:?}");
        gateway.get_policy_plugin().await.expect("the plugin");
    }
}

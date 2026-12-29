use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use mini_chat_sdk::{MiniChatModelPolicyPluginClientV1, MiniChatModelPolicyPluginSpecV1};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;
use types_registry_sdk::GtsId;

use super::config::StaticMiniChatPolicyPluginConfig;
use super::service::Service;

/// The instance segment of this plugin's GTS instance id. The id is fixed:
/// replicas that share a types registry must configure the same vendor and
/// priority, and change them together.
pub const INSTANCE_SUFFIX: &str = "cf.core._.static_mini_chat_model_policy.v1";

/// Static model policy plugin gear for mini-chat.
///
/// The runtime publishes its configured instance (`gts_publication`) before
/// any application `init`, once the configuration validates; `init` binds the
/// plugin to the admitted instance.
#[toolkit::gear(
    name = "static-mini-chat-model-policy-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
pub struct StaticMiniChatModelPolicyPlugin {
    service: OnceLock<Arc<Service>>,
}

impl Default for StaticMiniChatModelPolicyPlugin {
    fn default() -> Self {
        Self {
            service: OnceLock::new(),
        }
    }
}

/// The plugin's configuration, validated: publication and `init` read it the
/// same way, so an invalid catalog publishes nothing.
fn validated(
    cfg: StaticMiniChatPolicyPluginConfig,
) -> anyhow::Result<StaticMiniChatPolicyPluginConfig> {
    cfg.validate()
        .map_err(|e| anyhow::anyhow!("static model policy config: {e}"))?;
    Ok(cfg)
}

impl StaticMiniChatModelPolicyPlugin {
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg = validated(inputs.config_or_default()?)?;
        let (id, document) = PluginV1::<MiniChatModelPolicyPluginSpecV1>::build_registration(
            INSTANCE_SUFFIX,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for StaticMiniChatModelPolicyPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg = validated(ctx.config_or_default()?)?;
        info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            models = cfg.model_catalog.len(),
            "Loaded static mini-chat model policy plugin configuration"
        );
        // A missing manifest leaves the gear uninitialized, so init can retry.
        let manifest = ctx.gts_publication_manifest()?;

        let service = Arc::new(Service::new(
            cfg.model_catalog,
            cfg.kill_switches,
            cfg.default_standard_limits,
            cfg.default_premium_limits,
        ));
        self.service
            .set(service.clone())
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        let api: Arc<dyn MiniChatModelPolicyPluginClientV1> = service;
        bind_plugin_instances::<MiniChatModelPolicyPluginSpecV1, _>(
            &ctx.client_hub(),
            manifest.documents(),
            &api,
        )?;
        Ok(())
    }
}

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;
use types_registry_sdk::GtsId;

use mini_chat_sdk::{MiniChatAuditPluginClientV1, MiniChatAuditPluginSpecV1};

use super::config::StaticMiniChatAuditPluginConfig;
use super::service::Service;

/// The instance segment of this plugin's GTS instance id. The id is fixed:
/// replicas that share a types registry must configure the same vendor and
/// priority, and change them together.
pub const INSTANCE_SUFFIX: &str = "cf.core._.static_mini_chat_audit.v1";

/// Static audit plugin gear for mini-chat.
///
/// Logs all audit events via `tracing` for development and testing.
/// When `enabled: false` in config, the plugin is published and bound
/// normally but all emit methods return immediately without logging.
///
/// The runtime publishes its configured instance (`gts_publication`) before
/// any application `init`; `init` binds the plugin to the admitted instance.
#[toolkit::gear(
    name = "static-mini-chat-audit-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
pub struct StaticMiniChatAuditPlugin {
    service: OnceLock<Arc<Service>>,
}

impl Default for StaticMiniChatAuditPlugin {
    fn default() -> Self {
        Self {
            service: OnceLock::new(),
        }
    }
}

impl StaticMiniChatAuditPlugin {
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: StaticMiniChatAuditPluginConfig = inputs.config_or_default()?;
        let (id, document) = PluginV1::<MiniChatAuditPluginSpecV1>::build_registration(
            INSTANCE_SUFFIX,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for StaticMiniChatAuditPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: StaticMiniChatAuditPluginConfig = ctx.config_or_default()?;
        info!(
            enabled = cfg.enabled,
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "Loaded static mini-chat audit plugin configuration"
        );
        // A missing manifest leaves the gear uninitialized, so init can retry.
        let manifest = ctx.gts_publication_manifest()?;

        let service = Arc::new(Service {
            enabled: cfg.enabled,
        });
        self.service
            .set(service.clone())
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        let api: Arc<dyn MiniChatAuditPluginClientV1> = service;
        bind_plugin_instances::<MiniChatAuditPluginSpecV1, _>(
            &ctx.client_hub(),
            manifest.documents(),
            &api,
        )?;
        Ok(())
    }
}

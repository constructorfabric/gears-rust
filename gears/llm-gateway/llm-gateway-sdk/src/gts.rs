//! GTS schema definition for LLM Gateway provider plugins.
//!
//! The schema belongs to the LLM Gateway gear, which lists this crate in its
//! publication, `gts_publication(crates = [crate, llm_gateway_sdk])`, so the
//! runtime publishes it to the types-registry before any gear's `init`. That
//! gear does not exist yet: this crate only collects its declarations
//! ([`crate::gts_declarations`]), and a provider plugin must not list it on the
//! gateway's behalf. Each provider plugin publishes an instance of the schema
//! (`gts_publication(entities = …)`) and binds a scoped `ClientHub` client to
//! it, so the gateway can discover and resolve the plugin at runtime.
//!
//! Selection keys on **provider identity**: the instance's `provider_type`
//! carries the provider type the plugin serves, derived from Model Registry's
//! provider base type `gts.cf.genai.model.provider.v1~` (e.g.
//! `gts.cf.genai.model.provider.v1~cf.genai._.openai.v1~`). The gateway
//! resolves the model, reads its `gts_type`, and picks the plugin whose
//! `provider_type` matches (ties broken on `PluginV1.priority`).
//!
//! The instance's `tool_namespace` is the prefix of the provider-specific
//! tools the plugin accepts (`openai` for `openai:shell`); a provider tool
//! whose prefix does not match is rejected with `validation_error`
//! (`cpt-cf-llm-gateway-fr-provider-tools-v1`).

use gts::GtsTypeId;
use toolkit::gts::PluginV1;
use toolkit_gts::local::gts_type_schema;

/// GTS type definition for LLM Gateway provider plugin instances.
///
/// # Instance ID format
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~cf.llmgw.provider.plugin.v1~<vendor>.<package>.<name>.plugin.v1
/// ```
///
/// # Example
///
/// ```ignore
/// let instance_id = LlmGatewayProviderPluginSpecV1::gts_make_instance_id(
///     "cf.builtin.openai.plugin.v1",
/// );
///
/// let instance = PluginV1::<LlmGatewayProviderPluginSpecV1> {
///     id: instance_id.clone(),
///     vendor: "constructorfabric".to_owned(),
///     priority: 100,
///     properties: LlmGatewayProviderPluginSpecV1 {
///         provider_type: GtsTypeId::new("gts.cf.genai.model.provider.v1~cf.genai._.openai.v1~"),
///         tool_namespace: "openai".to_owned(),
///     },
/// };
///
/// // The document the plugin's `gts_publication(entities = …)` function returns.
/// let document = serde_json::to_value(&instance)?;
/// ```
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.llmgw.provider.plugin.v1~"),
    description = "LLM Gateway provider plugin specification",
    properties = "provider_type,tool_namespace",
)]
pub struct LlmGatewayProviderPluginSpecV1 {
    /// Provider type this plugin serves, derived from
    /// `gts.cf.genai.model.provider.v1~` (e.g.
    /// `gts.cf.genai.model.provider.v1~cf.genai._.openai.v1~`). Matched against
    /// `ModelInfoV1.gts_type` during plugin resolution.
    pub provider_type: GtsTypeId,
    /// Prefix of the provider-specific tools this plugin accepts (e.g.
    /// `openai` for `openai:shell`).
    pub tool_namespace: String,
}

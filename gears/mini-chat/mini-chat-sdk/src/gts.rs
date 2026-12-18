use toolkit::gts::PluginV1;
use toolkit_gts::gts_id;
use toolkit_gts::local::gts_type_schema;

/// Resource type for the mini-chat chat surface.
pub const CHAT_RESOURCE_TYPE: &str = gts_id!("cf.core.ai_chat.chat.v1~cf.core.mini_chat.chat.v1~");

/// Resource type for the mini-chat model surface.
pub const MODEL_RESOURCE_TYPE: &str =
    gts_id!("cf.core.ai_chat.model.v1~cf.core.mini_chat.model.v1~");

/// Resource type for the mini-chat user-quota surface.
pub const USER_QUOTA_RESOURCE_TYPE: &str =
    gts_id!("cf.core.ai_chat.user_quota.v1~cf.core.mini_chat.user_quota.v1~");

/// GTS type definition for mini-chat policy plugin instances.
///
/// The mini-chat gear publishes this type (it is in this crate's collector);
/// each plugin publishes an instance of it under its own instance ID, and the
/// mini-chat gear discovers plugins by listing the instances of this type on
/// the types registry's platform plane.
///
/// # Instance ID Format
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~<vendor>.<package>.mini_chat_model_policy.plugin.v1~
/// ```
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.mini_chat_model_policy.plugin.v1~"),
    description = "Mini-Chat Policy plugin specification",
    properties = "",
)]
pub struct MiniChatModelPolicyPluginSpecV1;

/// GTS type definition for mini-chat audit plugin instances.
///
/// # Instance ID Format
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~<vendor>.<package>.mini_chat_audit.plugin.v1~
/// ```
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.mini_chat_audit.plugin.v1~"),
    description = "Mini-Chat Audit plugin specification",
    properties = "",
)]
pub struct MiniChatAuditPluginSpecV1;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::{MiniChatAuditPluginSpecV1, MiniChatModelPolicyPluginSpecV1};

    /// The SDK's own collector, which the mini-chat gear publishes, holds the
    /// two plugin specs and nothing else.
    #[test]
    fn the_crate_collector_holds_exactly_the_plugin_specs() {
        let collected: std::collections::BTreeSet<String> = crate::gts_declarations()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let expected: std::collections::BTreeSet<String> = [
            MiniChatModelPolicyPluginSpecV1::gts_type_id().to_string(),
            MiniChatAuditPluginSpecV1::gts_type_id().to_string(),
        ]
        .into_iter()
        .collect();

        assert_eq!(collected, expected);
    }
}

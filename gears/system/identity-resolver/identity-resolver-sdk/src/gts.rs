//! GTS type of the plugins of the identity resolver. GTS gives types and their
//! instances an id. A plugin publishes an instance with its vendor and priority in the
//! types registry, a gear of the platform, and the resolver finds its plugin among
//! those instances.

use toolkit::gts::PluginV1;
use toolkit_gts::local::gts_type_schema;

/// GTS type of a plugin instance.
///
/// # Instance id
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~<vendor>.<package>.<name>.plugin.v1
/// ```
///
/// # Example
///
/// ```ignore
/// // In `gts_publication(entities = ...)` of the plugin gear:
/// let (id, document) = PluginV1::<IdentityResolverPluginSpecV1>::build_registration(
///     "cf.builtin.static_identity_resolver.plugin.v1",
///     vendor,
///     priority,
/// )?;
/// ```
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~"),
    description = "Identity Resolver plugin specification",
    properties = "",
)]
pub struct IdentityResolverPluginSpecV1;

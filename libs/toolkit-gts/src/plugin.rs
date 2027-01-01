//! Base GTS Type for toolkit plugin instances.
//!
//! Every toolkit plugin registers a well-known GTS Instance of this Type Schema
//! in `types-registry` so consumers can discover and resolve plugins at runtime.
//! Gear-specific plugin specs (e.g. `AuthZResolverPluginSpecV1`,
//! `TenantResolverPluginSpecV1`) derive from this base type via the upstream
//! `#[gts_macros::struct_to_gts_schema(base = PluginV1, ...)]` pattern.
//!
//! ## Renamed from `BaseToolkitPluginV1`
//!
//! This struct was previously named `BaseToolkitPluginV1` (and briefly
//! `ToolkitPluginV1`) and lived in `libs/toolkit/src/gts/plugin.rs`. It now
//! lives here, in the `toolkit-gts` crate, alongside other platform-wide
//! GTS base types. A deprecated type alias
//! `toolkit::gts::BaseToolkitPluginV1<P>` is retained in the toolkit crate for
//! backward compatibility of external (published-crate) consumers.

use crate::gts_type_schema;
use gts::GtsInstanceId;

/// Base Type Schema for all toolkit plugin instances.
///
/// Plugins of any kind (resolvers, gateways, policy engines, etc.) register a
/// well-known GTS Instance of this type in `types-registry`. The `properties`
/// generic holds the plugin-kind-specific spec type (derived from this base
/// via GTS type chaining).
///
/// GTS Type Identifier: `gts.cf.toolkit.plugins.plugin.v1~`
#[derive(Debug)]
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~"),
    description = "Base toolkit plugin schema",
    properties = "id,vendor,priority,properties",
    base = true
)]
pub struct PluginV1<P: gts::GtsSchema> {
    /// Full GTS Instance Identifier for this plugin instance.
    pub id: GtsInstanceId,
    /// Vendor name, used for plugin selection when multiple of the same kind
    /// are registered.
    pub vendor: String,
    /// Selection priority — lower = higher priority.
    pub priority: i16,
    /// Plugin-kind-specific spec (derived type's properties).
    pub properties: P,
}

impl<P: gts::GtsSchema + gts::GtsSerialize + Default> PluginV1<P> {
    /// Assembles a `PluginV1<P>` from runtime config and returns the pair
    /// `(instance_id, json_payload)` ready for the gear's GTS publication
    /// and for binding the scoped client under the same instance id.
    ///
    /// `P` is constructed internally via `P::default()`. Derived unit-struct
    /// plugin specs declared through `#[toolkit_gts::gts_type_schema(base = PluginV1, ...)]`
    /// must `#[derive(Default)]` so the caller only specifies the type
    /// once — in the turbofish.
    ///
    /// Typical usage in a plugin gear: publish the instance through the
    /// gear's `gts_publication(entities = …)`, and in `init()` bind the
    /// implementation as the scoped client of the admitted instance:
    ///
    /// The gear needs `types-registry-sdk` with its `rest-client` feature as a
    /// direct dependency: the `gts_publication` expansion uses the SDK's REST
    /// client, and the SDK enables no feature by default.
    ///
    /// ```ignore
    /// use toolkit::gts::PluginV1;
    /// use toolkit::gts_publication::GtsPublicationInputs;
    /// use toolkit::plugins::bind_plugin_instances;
    /// use types_registry_sdk::GtsId;
    ///
    /// #[toolkit::gear(name = "my-plugin", gts_publication(entities = MyPlugin::plugin_instance))]
    /// pub struct MyPlugin;
    ///
    /// impl MyPlugin {
    ///     /// The plugin instance, admitted to the platform catalogue by the
    ///     /// runtime before any application `init`.
    ///     fn plugin_instance(
    ///         _inputs: &GtsPublicationInputs<'_>,
    ///     ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
    ///         let (id, document) = PluginV1::<MyPluginSpecV1>::build_registration(
    ///             // Instance segment: four name tokens (vendor, package,
    ///             // namespace, type) plus the version — `gts-id` rejects a
    ///             // segment with fewer ("Too few tokens, min 5").
    ///             "<vendor>.<package>.<plugin_name>.plugin.v1",
    ///             "<vendor>",                               // vendor
    ///             0,                                        // priority
    ///         )?;
    ///         Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    ///     }
    /// }
    ///
    /// // In `MyPlugin::init`: bind the client to the instance the runtime admitted.
    /// let api: Arc<dyn MyPluginClient> = Arc::new(MyPluginImpl::new(/* … */));
    /// bind_plugin_instances::<MyPluginSpecV1, _>(
    ///     &ctx.client_hub(),
    ///     ctx.gts_publication_manifest()?.documents(),
    ///     &api,
    /// )?;
    /// ```
    ///
    /// Publish through the gear's publication rather than a runtime write
    /// with the legacy `TypesRegistryClient::register(...)`: consumers that
    /// discover plugins in the platform catalogue
    /// (`PlatformTypesRegistryApi`) never see legacy writes made after
    /// start-up, so a plugin registered that way is never found by them.
    ///
    /// The final instance id is `P::SCHEMA_ID + instance_segment` (e.g.
    /// `gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.static_authn_resolver.plugin.v1`).
    /// This helper only builds the payload; publication stays with the
    /// caller's gear.
    ///
    /// For plugin specs that carry *real* data in `P` (rare — most specs
    /// are unit-struct markers), bypass this helper and construct
    /// `PluginV1 { id, vendor, priority, properties }` manually.
    ///
    /// # Errors
    ///
    /// Returns a `serde_json::Error` if serialisation fails (should not
    /// happen for well-formed derived specs produced by
    /// `#[struct_to_gts_schema(base = PluginV1, ...)]`).
    pub fn build_registration(
        instance_segment: &str,
        vendor: impl Into<String>,
        priority: i16,
    ) -> serde_json::Result<(GtsInstanceId, serde_json::Value)> {
        let id = GtsInstanceId::new(<P as gts::GtsSchema>::TYPE_ID, instance_segment);
        let instance = Self {
            id: id.clone(),
            vendor: vendor.into(),
            priority,
            properties: P::default(),
        };
        let payload = serde_json::to_value(&instance)?;
        Ok((id, payload))
    }
}

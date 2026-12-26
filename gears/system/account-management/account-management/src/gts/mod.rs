//! Account-management's GTS declarations and configured schema templates.
//!
//! Permissions use the crate-local inventory. The root tenant-type template
//! only generates a schema; the startup manifest publishes its configured ID
//! and traits instead of adding an unconditional inventory declaration.

use serde_json::Value;
use toolkit::gts::PluginV1;
use types_registry_sdk::GtsId;

mod permissions;
mod rg_types;
pub mod root_type;

/// The instance under which AM publishes a plugin of the type `P`, as its id and
/// its document. Whoever selects a plugin does it by `vendor` and `priority`.
///
/// # Errors
///
/// When the instance has no valid id or cannot be serialized.
pub fn plugin_instance<P>(
    segment: &str,
    vendor: &str,
    priority: i16,
) -> anyhow::Result<(GtsId, Value)>
where
    P: ::gts::GtsSchema + ::gts::GtsSerialize + Default,
{
    let (id, document) = PluginV1::<P>::build_registration(segment, vendor, priority)?;
    Ok((GtsId::try_new(id.as_ref())?, document))
}

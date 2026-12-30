//! GTS identifiers owned by the graph-storage gear.
//!
//! The base ontology (three abstract bases, six family types) lives in this
//! crate's `schemas/` directory: the gear registers it in each tenant's type
//! catalogue at boot, and this crate declares it, with the schemas of the
//! authorization resources that are not graph types, in its declaration
//! collector ([`crate::gts_declarations`]). The graph-storage gear lists this
//! crate in its `gts_publication`, so the runtime publishes the documents to
//! the platform types-registry with the gear's own. These constants name the
//! types and the resource types authorization decisions use.

use toolkit_gts::gts_id;
use toolkit_gts::local::gts_type_schema_raw;

// --- ontology bases (abstract; uninstantiable) ------------------------------

/// Node base: every registrable node type derives from this.
pub const NODE_BASE_TYPE: &str = gts_id!("cf.core.graph.node.v1~");
/// Edge base.
pub const EDGE_BASE_TYPE: &str = gts_id!("cf.core.graph.edge.v1~");
/// Attribute base.
pub const ATTRIBUTE_BASE_TYPE: &str = gts_id!("cf.core.graph.attribute.v1~");

// --- family types (abstract; producers derive from these) -------------------

pub const OWNED_NODE_TYPE: &str = gts_id!("cf.core.graph.node.v1~cf.core.graph.owned_node.v1~");
pub const REFERENCE_NODE_TYPE: &str =
    gts_id!("cf.core.graph.node.v1~cf.core.graph.reference_node.v1~");
pub const PHANTOM_NODE_TYPE: &str = gts_id!("cf.core.graph.node.v1~cf.core.graph.phantom_node.v1~");
pub const STATIC_EDGE_TYPE: &str = gts_id!("cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~");
pub const ANALYSIS_EDGE_TYPE: &str =
    gts_id!("cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~");
pub const PROVENANCE_ATTRIBUTE_TYPE: &str =
    gts_id!("cf.core.graph.attribute.v1~cf.core.graph.provenance.v1~");

// --- authorization resource types --------------------------------------------

/// Resource type of a graph node, used for authorization decisions.
pub const NODE_RESOURCE: &str = gts_id!("cf.core.graph.node.v1~");
/// Resource type of a graph edge.
pub const EDGE_RESOURCE: &str = gts_id!("cf.core.graph.edge.v1~");
/// Resource type of a registered ontology type.
pub const TYPE_RESOURCE: &str = gts_id!("cf.core.graph.type.v1~");
/// Resource type of a tenant's graph as a whole: what offboarding acts on.
pub const TENANT_RESOURCE: &str = gts_id!("cf.core.graph.tenant.v1~");

// --- published schemas -------------------------------------------------------

// Build the tenant catalogue and the published declarations from one list of SDK files.
macro_rules! base_schemas {
    ($($id:ident => $file:literal),+ $(,)?) => {
        /// The nine base-ontology schemas embedded from this crate's `schemas/`.
        /// Keep them inside the SDK so `cargo package` includes the files.
        pub const BASE_SCHEMAS: [(&str, &str); 9] = [$(($id, include_str!($file))),+];

        $(gts_type_schema_raw!($id, || include_str!($file).to_owned());)+
    };
}

base_schemas! {
    NODE_BASE_TYPE => "../schemas/gts.cf.core.graph.node.v1~.schema.json",
    EDGE_BASE_TYPE => "../schemas/gts.cf.core.graph.edge.v1~.schema.json",
    ATTRIBUTE_BASE_TYPE => "../schemas/gts.cf.core.graph.attribute.v1~.schema.json",
    OWNED_NODE_TYPE => "../schemas/gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~.schema.json",
    REFERENCE_NODE_TYPE => "../schemas/gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~.schema.json",
    PHANTOM_NODE_TYPE => "../schemas/gts.cf.core.graph.node.v1~cf.core.graph.phantom_node.v1~.schema.json",
    STATIC_EDGE_TYPE => "../schemas/gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~.schema.json",
    ANALYSIS_EDGE_TYPE => "../schemas/gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~.schema.json",
    PROVENANCE_ATTRIBUTE_TYPE => "../schemas/gts.cf.core.graph.attribute.v1~cf.core.graph.provenance.v1~.schema.json",
}

/// Schema of [`TYPE_RESOURCE`], the resource the type-catalogue permissions
/// name. Not part of the ontology, so not in [`BASE_SCHEMAS`] and never
/// registered as a graph type: it is published only so the policy-engine,
/// which refuses a policy naming a resource type the registry does not know,
/// accepts one naming the type catalogue without a wildcard.
pub const TYPE_RESOURCE_SCHEMA: &str =
    include_str!("../schemas/gts.cf.core.graph.type.v1~.schema.json");

/// Schema of [`TENANT_RESOURCE`], the resource the offboarding permission
/// names. Published for the same reason as [`TYPE_RESOURCE_SCHEMA`].
pub const TENANT_RESOURCE_SCHEMA: &str =
    include_str!("../schemas/gts.cf.core.graph.tenant.v1~.schema.json");

/// Every schema this crate publishes: the ontology and the two resources.
pub fn published_schemas() -> impl Iterator<Item = (&'static str, &'static str)> {
    BASE_SCHEMAS.into_iter().chain([
        (TYPE_RESOURCE, TYPE_RESOURCE_SCHEMA),
        (TENANT_RESOURCE, TENANT_RESOURCE_SCHEMA),
    ])
}

gts_type_schema_raw!(TYPE_RESOURCE, || TYPE_RESOURCE_SCHEMA.to_owned());
gts_type_schema_raw!(TENANT_RESOURCE, || TENANT_RESOURCE_SCHEMA.to_owned());

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// The crate collector is what the gear publishes: it holds every schema
    /// of the crate, as embedded, and nothing else.
    #[test]
    fn the_crate_collector_holds_exactly_the_published_schemas() {
        let collected: BTreeMap<String, String> = crate::gts_declarations().into_iter().collect();
        let published: BTreeMap<String, String> = published_schemas()
            .map(|(id, schema)| (id.to_owned(), schema.to_owned()))
            .collect();

        assert_eq!(published.len(), BASE_SCHEMAS.len() + 2);
        assert_eq!(collected, published);
    }
}

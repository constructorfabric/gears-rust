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

use toolkit_gts::{InventoryTypeSchema, gts_id, inventory};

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

/// The nine base-ontology schemas, embedded from this crate's `schemas/`, so
/// the gear's boot registration, the types-registry and the published schema
/// files cannot drift apart. Inside the crate because `cargo package` ships
/// nothing outside it.
pub const BASE_SCHEMAS: [(&str, &str); 9] = [
    (
        NODE_BASE_TYPE,
        include_str!("../schemas/gts.cf.core.graph.node.v1~.schema.json"),
    ),
    (
        EDGE_BASE_TYPE,
        include_str!("../schemas/gts.cf.core.graph.edge.v1~.schema.json"),
    ),
    (
        ATTRIBUTE_BASE_TYPE,
        include_str!("../schemas/gts.cf.core.graph.attribute.v1~.schema.json"),
    ),
    (
        OWNED_NODE_TYPE,
        include_str!(
            "../schemas/gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~.schema.json"
        ),
    ),
    (
        REFERENCE_NODE_TYPE,
        include_str!(
            "../schemas/gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~.schema.json"
        ),
    ),
    (
        PHANTOM_NODE_TYPE,
        include_str!(
            "../schemas/gts.cf.core.graph.node.v1~cf.core.graph.phantom_node.v1~.schema.json"
        ),
    ),
    (
        STATIC_EDGE_TYPE,
        include_str!(
            "../schemas/gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~.schema.json"
        ),
    ),
    (
        ANALYSIS_EDGE_TYPE,
        include_str!(
            "../schemas/gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~.schema.json"
        ),
    ),
    (
        PROVENANCE_ATTRIBUTE_TYPE,
        include_str!(
            "../schemas/gts.cf.core.graph.attribute.v1~cf.core.graph.provenance.v1~.schema.json"
        ),
    ),
];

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

/// Submits a schema document to this crate's collector, which the gear's
/// publication reads, and to the process-wide inventory, as the
/// `toolkit_gts::local` macros do for a declaration they can express.
macro_rules! publish_schema {
    ($type_id:expr, $schema:expr) => {
        inventory::submit! {
            InventoryTypeSchema {
                type_id: $type_id,
                schema_fn: || $schema.to_owned(),
            }
        }
        inventory::submit! {
            crate::__toolkit_gts_inventory::TypeSchema(InventoryTypeSchema {
                type_id: $type_id,
                schema_fn: || $schema.to_owned(),
            })
        }
    };
}

macro_rules! publish_base_schema {
    ($index:literal) => {
        publish_schema!(BASE_SCHEMAS[$index].0, BASE_SCHEMAS[$index].1);
    };
}

publish_base_schema!(0);
publish_base_schema!(1);
publish_base_schema!(2);
publish_base_schema!(3);
publish_base_schema!(4);
publish_base_schema!(5);
publish_base_schema!(6);
publish_base_schema!(7);
publish_base_schema!(8);

// Nine entries above for nine schemas; a tenth schema without a tenth entry
// fails to compile here rather than going unpublished.
const _: () = assert!(BASE_SCHEMAS.len() == 9);

publish_schema!(TYPE_RESOURCE, TYPE_RESOURCE_SCHEMA);
publish_schema!(TENANT_RESOURCE, TENANT_RESOURCE_SCHEMA);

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

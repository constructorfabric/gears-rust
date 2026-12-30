//! Migrations of the built-in `PostgreSQL` store.
//!
//! Raw SQL is permitted here and nowhere else: `tsvector` generation, partial
//! indexes, HNSW and identity columns are all beyond what
//! `sea-orm-migration`'s schema builder models.

use sea_orm_migration::prelude::*;

pub mod m0001_initial_schema;
pub mod m0002_property_graph;
pub mod m0003_embedding_space;
pub mod m0004_element_envelope;
pub mod m0005_payload_index;
pub mod m0006_type_revision;
pub mod m0007_source_namespace_owner;
pub mod m0008_edge_scope_owner;
pub mod m0009_read_path_indexes;
pub mod m0010_drop_property_graph;
pub mod m0011_empty_discriminator;
pub mod m0012_tombstoned_payload_index;
pub mod m0013_edge_listing_indexes;
pub mod m0014_tenant_offboarding;
pub mod m0015_edge_version;
pub mod m0016_drop_covered_indexes;

/// Text-search configuration used for both the GIN index expression and every
/// lexical query. One constant, so predicate and index cannot drift apart —
/// a mismatch would silently stop using the index rather than fail.
pub const FTS_CONFIG: &str = "simple";

pub struct Migrator;

impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m0001_initial_schema::Migration),
            Box::new(m0002_property_graph::Migration),
            Box::new(m0003_embedding_space::Migration),
            Box::new(m0004_element_envelope::Migration),
            Box::new(m0005_payload_index::Migration),
            Box::new(m0006_type_revision::Migration),
            Box::new(m0007_source_namespace_owner::Migration),
            Box::new(m0008_edge_scope_owner::Migration),
            Box::new(m0009_read_path_indexes::Migration),
            Box::new(m0010_drop_property_graph::Migration),
            Box::new(m0011_empty_discriminator::Migration),
            Box::new(m0012_tombstoned_payload_index::Migration),
            Box::new(m0013_edge_listing_indexes::Migration),
            Box::new(m0014_tenant_offboarding::Migration),
            Box::new(m0015_edge_version::Migration),
            Box::new(m0016_drop_covered_indexes::Migration),
        ]
    }
}

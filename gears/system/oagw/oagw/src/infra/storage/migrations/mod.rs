//! OAGW schema migrations.
//!
//! `ToolKit` collects this list through `DatabaseCapability::migrations` and
//! runs whatever is outstanding before the gear serves, aborting startup if one
//! fails. Without a configured database no migration runs.
//!
//! The runner applies them in name order, so a new migration takes a later
//! `mYYYYMMDD_NNNNNN_` prefix than every existing one.

use sea_orm_migration::prelude::*;

mod m20261005_000001_create_upstreams_and_routes;
mod m20261012_000001_create_registry_state;
mod m20261119_000001_add_upstream_circuit_breaker;
mod m20261224_000001_add_revision;
mod m20261229_000001_add_incarnation;

/// The gear's migrations, oldest first.
pub(crate) struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261005_000001_create_upstreams_and_routes::Migration),
            Box::new(m20261012_000001_create_registry_state::Migration),
            Box::new(m20261119_000001_add_upstream_circuit_breaker::Migration),
            Box::new(m20261224_000001_add_revision::Migration),
            Box::new(m20261229_000001_add_incarnation::Migration),
        ]
    }
}

#[cfg(test)]
#[path = "migration_tests.rs"]
mod migration_tests;

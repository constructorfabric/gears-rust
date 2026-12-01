//! The example's own migrations.

use sea_orm_migration::{MigrationTrait, MigratorTrait};

use super::{
    m20261202_000001_reports, m20261202_000002_worker_consumer_group,
    m20261202_000003_consumer_offsets,
};

/// The example's tables, one migration each. The runner applies a gear's
/// migrations sorted by name, so their order here does not matter.
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261202_000001_reports::Migration),
            Box::new(m20261202_000002_worker_consumer_group::Migration),
            Box::new(m20261202_000003_consumer_offsets::Migration),
        ]
    }
}

//! Database migrations of the Task Engine.

use sea_orm_migration::prelude::*;

mod m20261224_000001_initial_schema;
pub mod schema;

/// The migrations of the gear, in the order they are applied.
pub struct Migrator;

/// Every migration of the gear's database: its own tables, the outbox that
/// delivers task events to the Event Broker, and the table of the producer
/// registration. The last two are the platform's; they are applied whether
/// or not publishing is enabled, so enabling it needs no migration.
#[must_use]
pub fn all() -> Vec<Box<dyn MigrationTrait>> {
    let mut migrations = Migrator::migrations();
    match toolkit_db::outbox::outbox_migrations_with_prefix(
        crate::infra::publisher::OUTBOX_TABLE_PREFIX,
    ) {
        Ok(outbox) => migrations.extend(outbox),
        // A test reads this function, so the prefix is known to be valid.
        Err(error) => tracing::error!(%error, "the outbox tables of task-engine are not created"),
    }
    migrations.extend(event_broker_sdk::producer_registration_migrations());
    migrations
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(m20261224_000001_initial_schema::Migration)]
    }
}

//! The reports database's migrations. Both roles migrate the same set
//! (`ReportsGear`'s `DatabaseCapability`): the example's two tables, written
//! with the schema builder so one definition serves `SQLite` and
//! `PostgreSQL`, the event broker SDK's consumer offsets table from the SDK's
//! own DDL, then toolkit-db's outbox tables and the SDK's producer
//! registrations.

mod m20261202_000001_reports;
mod m20261202_000002_worker_consumer_group;
mod m20261202_000003_consumer_offsets;
mod migrator;

pub use migrator::Migrator;

#[cfg(test)]
#[path = "migrations_tests.rs"]
mod migrations_tests;

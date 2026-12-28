//! D-570: a plan revision may offer a free trial.
//!
//! A forward migration. `pricing_plan_revision` gains `trial_unit` and `trial_count`, both null on
//! every stored revision, which offers no trial. They are set and cleared together, and a set
//! length is 1 to 365 days or 1 to 72 hours (`domain::trial`). No row is rewritten.
//!
//! Both engines add the columns in place. On `SQLite` the CHECK rides on `trial_count`'s column,
//! which `down` therefore drops first. Each step is skipped when it is already done (Postgres
//! `IF [NOT] EXISTS`; on `SQLite` the catalog is read first), so a replay changes nothing.
//!
//! `down()` drops the columns, and each authored length with them.
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const PG_UP: &[&str] = &[
    "ALTER TABLE bss.pricing_plan_revision \
     ADD COLUMN IF NOT EXISTS trial_unit text, \
     ADD COLUMN IF NOT EXISTS trial_count integer",
    "ALTER TABLE bss.pricing_plan_revision \
     DROP CONSTRAINT IF EXISTS chk_pricing_plan_revision_trial",
    "ALTER TABLE bss.pricing_plan_revision ADD CONSTRAINT chk_pricing_plan_revision_trial CHECK (\
     (trial_unit IS NULL AND trial_count IS NULL) OR \
     (trial_unit IS NOT NULL AND trial_count IS NOT NULL AND (\
     (trial_unit = 'day' AND trial_count BETWEEN 1 AND 365) OR \
     (trial_unit = 'hour' AND trial_count BETWEEN 1 AND 72))))",
];
/// The CHECK names both columns, so it goes with them.
const PG_DOWN: &[&str] = &["ALTER TABLE bss.pricing_plan_revision \
     DROP COLUMN IF EXISTS trial_count, \
     DROP COLUMN IF EXISTS trial_unit"];
const SQLITE_UP: &[(&str, &str)] = &[
    (
        "trial_unit",
        "ALTER TABLE pricing_plan_revision ADD COLUMN trial_unit text",
    ),
    (
        "trial_count",
        "ALTER TABLE pricing_plan_revision ADD COLUMN trial_count integer \
         CONSTRAINT chk_pricing_plan_revision_trial CHECK (\
         (trial_unit IS NULL AND trial_count IS NULL) OR \
         (trial_unit IS NOT NULL AND trial_count IS NOT NULL AND (\
         (trial_unit = 'day' AND trial_count BETWEEN 1 AND 365) OR \
         (trial_unit = 'hour' AND trial_count BETWEEN 1 AND 72))))",
    ),
];
const SQLITE_DOWN: &[(&str, &str)] = &[
    (
        "trial_count",
        "ALTER TABLE pricing_plan_revision DROP COLUMN trial_count",
    ),
    (
        "trial_unit",
        "ALTER TABLE pricing_plan_revision DROP COLUMN trial_unit",
    ),
];

/// Whether `pricing_plan_revision` has `column`, on `SQLite`.
async fn sqlite_has(manager: &SchemaManager<'_>, column: &str) -> Result<bool, DbErr> {
    let rows = manager
        .get_connection()
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!(
                "SELECT name AS v FROM pragma_table_info('pricing_plan_revision') \
                 WHERE name = '{column}'"
            ),
        ))
        .await?;
    Ok(!rows.is_empty())
}
/// Run each statement whose column is not yet in the state it leaves: present after `up`, absent
/// after `down`.
async fn sqlite_steps(
    manager: &SchemaManager<'_>,
    name: &str,
    steps: &[(&str, &str)],
    present_after: bool,
) -> Result<(), DbErr> {
    for (column, sql) in steps {
        if sqlite_has(manager, column).await? != present_after {
            super::exec_backend(name, manager, &[], &[sql]).await?;
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        match manager.get_database_backend() {
            DatabaseBackend::Sqlite => sqlite_steps(manager, self.name(), SQLITE_UP, true).await,
            _ => super::exec_backend(self.name(), manager, PG_UP, &[]).await,
        }
    }
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        match manager.get_database_backend() {
            DatabaseBackend::Sqlite => sqlite_steps(manager, self.name(), SQLITE_DOWN, false).await,
            _ => super::exec_backend(self.name(), manager, PG_DOWN, &[]).await,
        }
    }
}

#[cfg(test)]
#[path = "m20261219_000025_plan_trial_tests.rs"]
mod tests;

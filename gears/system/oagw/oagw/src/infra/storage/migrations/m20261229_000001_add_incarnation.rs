//! `oagw_upstream.incarnation` and `oagw_route.incarnation` (ADR-0009): a
//! random UUID the create writes and nothing changes. It tells a row from an
//! earlier one with the same ID, which a types-registry row removed and added
//! back has, at the same `revision`.
//!
//! Rows written before have `NULL`, which is read as the row's own ID: fixed
//! for as long as the row lives, and no later creation can draw it. A replica
//! of the previous version that still inserts during a rollout leaves `NULL`
//! too.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [Tables::OagwUpstream, Tables::OagwRoute] {
            // `MySQL` commits each `ALTER TABLE` by itself: a run cut off
            // between the two starts over with the first column in place.
            if manager
                .has_column(table.to_string(), Incarnation.to_string())
                .await?
            {
                continue;
            }
            manager
                .alter_table(
                    Table::alter()
                        .table(table)
                        .add_column(ColumnDef::new(Incarnation).uuid().null())
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [Tables::OagwRoute, Tables::OagwUpstream] {
            // As in `up`: a run cut off between the two starts over.
            if !manager
                .has_column(table.to_string(), Incarnation.to_string())
                .await?
            {
                continue;
            }
            manager
                .alter_table(
                    Table::alter()
                        .table(table)
                        .drop_column(Incarnation)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(DeriveIden, Clone, Copy)]
enum Tables {
    OagwUpstream,
    OagwRoute,
}

#[derive(DeriveIden)]
struct Incarnation;

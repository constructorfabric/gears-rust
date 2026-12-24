//! `oagw_upstream.revision` and `oagw_route.revision` (ADR-0009, ADR-0018
//! *Conditional Writes*): a counter every update raises, the validator of a
//! conditional write. Rows written before start at 1, as a create does.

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
                .has_column(table.to_string(), Revision.to_string())
                .await?
            {
                continue;
            }
            manager
                .alter_table(
                    Table::alter()
                        .table(table)
                        .add_column(ColumnDef::new(Revision).big_integer().not_null().default(1))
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
                .has_column(table.to_string(), Revision.to_string())
                .await?
            {
                continue;
            }
            manager
                .alter_table(Table::alter().table(table).drop_column(Revision).to_owned())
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
struct Revision;

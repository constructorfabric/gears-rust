//! `reports`: one row per completed expense report, with its amounts, the
//! worker pod that handled it and when. The key is the tenant and the report
//! id: an id is unique in its tenant, and another tenant may use the same one.
//! `reports_tenant` indexes the rows by tenant; `reports_owner_recent` orders
//! an owner's reports newest first.

use sea_orm_migration::prelude::*;

/// The largest amount of one category, in cents.
const MAX_AMOUNT_CENTS: i64 = 1_000_000;

/// `handled_by` holds the worker's pod id (`REPLICA_ID`, else the host name),
/// at most 64 bytes, Linux's `HOST_NAME_MAX`.
const HANDLED_BY_LEN: u32 = 64;

#[derive(DeriveMigrationName)]
pub(super) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use Reports as T;
        manager
            .create_table(
                Table::create()
                    .table(T::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(T::ReportId).uuid().not_null())
                    .col(ColumnDef::new(T::TenantId).uuid().not_null())
                    .col(ColumnDef::new(T::OwnerId).uuid().not_null())
                    .col(
                        ColumnDef::new(T::TravelCents)
                            .big_integer()
                            .not_null()
                            .check(Expr::col(T::TravelCents).between(1, MAX_AMOUNT_CENTS)),
                    )
                    .col(
                        ColumnDef::new(T::MealsCents)
                            .big_integer()
                            .not_null()
                            .check(Expr::col(T::MealsCents).between(1, MAX_AMOUNT_CENTS)),
                    )
                    .col(
                        ColumnDef::new(T::TotalCents)
                            .big_integer()
                            .not_null()
                            .check(
                                Expr::col(T::TotalCents)
                                    .eq(Expr::col(T::TravelCents).add(Expr::col(T::MealsCents))),
                            ),
                    )
                    .col(
                        ColumnDef::new(T::HandledBy)
                            .string_len(HANDLED_BY_LEN)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(T::CompletedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .primary_key(Index::create().col(T::TenantId).col(T::ReportId).primary())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("reports_tenant")
                    .table(T::Table)
                    .col(T::TenantId)
                    .if_not_exists()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("reports_owner_recent")
                    .table(T::Table)
                    .col(T::TenantId)
                    .col(T::OwnerId)
                    .col((T::CompletedAt, IndexOrder::Desc))
                    .col((T::ReportId, IndexOrder::Desc))
                    .if_not_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden, Clone, Copy)]
enum Reports {
    Table,
    ReportId,
    TenantId,
    OwnerId,
    TravelCents,
    MealsCents,
    TotalCents,
    HandledBy,
    CompletedAt,
}

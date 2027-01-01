//! An edge's own version, for compare-and-set on edges.
//!
//! A node has carried `version` since m0004: 1 on insert, advanced by every
//! update, compared by `NodeSpec::expected_version`. An edge had none, so two
//! writers of one relation's payload were last-writer-wins with no way to
//! say "only if nobody wrote it since I read it". The column starts at 1
//! for every stored edge, as a node's did. A constant default adds the
//! column without rewriting the table.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE edge ADD COLUMN IF NOT EXISTS version BIGINT NOT NULL DEFAULT 1",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE edge DROP COLUMN IF EXISTS version")
            .await?;
        Ok(())
    }
}

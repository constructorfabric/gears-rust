//! Three indexes a wider one already answers for (gears-rust #7053).
//!
//! `idx_node_type`, `idx_edge_src` and `idx_edge_dst` (m0001) are each the
//! leading columns of a later index under the same `deleted_at IS NULL`
//! predicate: `idx_node_type_key` (m0009), `idx_edge_src_page` and
//! `idx_edge_dst_page` (m0013). Every lookup they serve the wider one serves,
//! and each was maintained on every insert. `idx_edge_type` stays: no other
//! index leads with an edge's type.
//!
//! `DROP INDEX` takes an `ACCESS EXCLUSIVE` lock on the table, for as long as
//! it takes to unlink the files and not in proportion to the rows. It waits
//! for the statements already running, and new ones wait behind it.
//! `CONCURRENTLY` cannot run in the transaction the migration runner opens
//! (#5011).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r"
DROP INDEX IF EXISTS idx_node_type;
DROP INDEX IF EXISTS idx_edge_src;
DROP INDEX IF EXISTS idx_edge_dst;
                ",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r"
CREATE INDEX IF NOT EXISTS idx_node_type
    ON node (tenant_id, gts_node_type_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_edge_src
    ON edge (tenant_id, src_node_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_edge_dst
    ON edge (tenant_id, dst_node_id) WHERE deleted_at IS NULL;
                ",
            )
            .await?;
        Ok(())
    }
}

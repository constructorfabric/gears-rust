//! Move every stored group type from `gts.cf.core.rg.group.v1~` to
//! `gts.cf.core.rg.group.v2~`, keeping dictionary keys.
//!
//! The v2 base carries a closed traits schema with `blocks_tenant_deletion`,
//! which the types registry refuses as a revision of the already published
//! `v1~` base. Derived types are published again under `v2~`; this rewrite
//! moves the groups and memberships that reference the old identifiers with
//! them. The keys stay, so no group or membership row changes.
use sea_orm_migration::prelude::*;
use toolkit_gts::gts_id;

use super::m20261120_000001_group_and_tenant_type_prefixes::rename_group_prefix;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        rename_group_prefix(
            manager,
            gts_id!("cf.core.rg.group.v1~"),
            gts_id!("cf.core.rg.group.v2~"),
        )
        .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "irreversible group type move to v2: restore the pre-upgrade backup to recover the v1 IDs".into(),
        ))
    }
}

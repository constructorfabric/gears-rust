//! `SeaORM` migrations for the Account Management gear.
//!
//! * `m0001_initial_schema` — `tenants`, `tenant_closure`,
//!   `tenant_metadata` tables with every column and index needed by
//!   the storage-floor repository.
//! * `m0002_add_terminal_failure_columns` — `tenants.terminal_failure_at`
//!   column for provisioning-reaper terminal-failure handling
//!   (operator-action-required state that keeps the row out of the
//!   automatic reaper retry loop).
//! * `m0003_create_integrity_check_runs` —
//!   `integrity_check_runs` single-flight gate table for the
//!   Rust-side hierarchy-integrity check (singleton-row table with a
//!   `CHECK (id = 1)` PK so concurrent acquires collide on
//!   unique-violation, lifecycle-bound to the integrity-check
//!   transaction).
//! * `m0004_create_conversion_requests` — `conversion_requests` and
//!   `tenant_idp_metadata` tables. The former backs the
//!   managed/self-managed dual-consent conversion state machine (with
//!   the partial unique index that enforces the at-most-one-pending
//!   invariant per tenant); the latter holds the plugin-private
//!   per-tenant state AM echoes through `TenantContext::metadata` on
//!   every `IdP` call, separated from public `tenant_metadata` so
//!   plugin internals do not leak through the public metadata REST
//!   surface.
//! * `m0005_tenant_metadata_indexes` — adds
//!   `idx_tenant_metadata_schema ON tenant_metadata(schema_uuid)`
//!   for the FEATURE 2.7 (Tenant Metadata) walk-up resolver and
//!   future per-schema cross-tenant scans. The `tenant_metadata`
//!   table itself is owned by `m0001`; this migration only adds the
//!   secondary index.
//! * `m0006_add_conversion_audit_comments` — adds four nullable
//!   per-transition audit comment columns to `conversion_requests`
//!   (`requested_comment`, `approved_comment`, `cancelled_comment`,
//!   `rejected_comment`) with `length BETWEEN 1 AND 1000` `CHECK`
//!   guards. Per-decision storage preserves the full audit story
//!   across the dual-consent lifecycle — the counterparty's
//!   "why approved" cannot rewrite the initiator's "why requested".
//! * `m0007_create_am_leases` — `am_leases` distributed-lease table
//!   backing the hierarchy-integrity coordinator (`infra::lease` +
//!   `domain::integrity_check::coordinator`). PK on `key` lets
//!   future singleton coordination domains slot in without schema
//!   work, such as the retirement sweep.
//! * `m0008_drop_integrity_check_runs` — drops the legacy
//!   `integrity_check_runs` table from `m0003`. The coordinator
//!   above is the only coordination primitive going forward; the
//!   table is unused after that commit shipped.
//! * `m0009_create_pending_user_deprovisions`: user deletions that have
//!   started but not yet finished.
//! * `m0010_create_user_groups`: `user_groups` and
//!   `user_group_write_state`, the store of tenant-owned user groups and
//!   the row that makes the group writers of a tenant take turns.
//! * `m0011_create_user_group_operations`: the stored answers of keyed
//!   user-group requests, and the deletions of groups.
//! * `m0012_create_user_group_memberships`: `user_group_memberships`, the
//!   links between users and groups, `user_group_removals`, who was removed a
//!   short time ago, and `user_group_grant_mode`, whether roles can be assigned
//!   to groups.
//! * `m0013_extend_pending_user_deprovisions`: how far the deletion of a user
//!   has come, and which attempt was the last one.
//!
//! The tables of the user-group outbox follow. The `ToolKit` owns them, see
//! [`crate::infra::user_group::outbox`].

use sea_orm_migration::prelude::*;

pub mod m0001_initial_schema;
pub mod m0002_add_terminal_failure_columns;
pub mod m0003_create_integrity_check_runs;
pub mod m0004_create_conversion_requests;
pub mod m0005_tenant_metadata_indexes;
pub mod m0006_add_conversion_audit_comments;
pub mod m0007_create_am_leases;
pub mod m0008_drop_integrity_check_runs;
pub mod m0009_create_pending_user_deprovisions;
pub mod m0010_create_user_groups;
pub mod m0011_create_user_group_operations;
pub mod m0012_create_user_group_memberships;
pub mod m0013_extend_pending_user_deprovisions;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations: Vec<Box<dyn MigrationTrait>> = vec![
            Box::new(m0001_initial_schema::Migration),
            Box::new(m0002_add_terminal_failure_columns::Migration),
            Box::new(m0003_create_integrity_check_runs::Migration),
            Box::new(m0004_create_conversion_requests::Migration),
            Box::new(m0005_tenant_metadata_indexes::Migration),
            Box::new(m0006_add_conversion_audit_comments::Migration),
            Box::new(m0007_create_am_leases::Migration),
            Box::new(m0008_drop_integrity_check_runs::Migration),
            Box::new(m0009_create_pending_user_deprovisions::Migration),
            Box::new(m0010_create_user_groups::Migration),
            Box::new(m0011_create_user_group_operations::Migration),
            Box::new(m0012_create_user_group_memberships::Migration),
            Box::new(m0013_extend_pending_user_deprovisions::Migration),
        ];
        migrations.extend(crate::infra::user_group::outbox::migrations());
        migrations
    }
}

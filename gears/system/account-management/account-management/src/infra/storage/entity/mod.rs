//! `SeaORM` entity definitions for AM-owned tables.
//!
//! Each gear mirrors exactly one table declared in the migration set.
//! Entities contain no domain logic — they are `sea_orm` value types used
//! by the repository implementation layer.

pub mod am_leases;
pub mod conversion_requests;
pub mod pending_user_deprovisions;
pub mod tenant_closure;
pub mod tenant_idp_metadata;
pub mod tenant_metadata;
pub mod tenants;
pub mod user_group_grant_mode;
pub mod user_group_memberships;
pub mod user_group_operations;
pub mod user_group_removals;
pub mod user_group_write_state;
pub mod user_groups;

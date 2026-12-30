//! `SeaORM` entity for the AM-owned `tenants` table.
//!
//! Each row stores the tenant and its absolute path.
//! See DESIGN §3.7. The `status` and `depth`
//! fields are stored as `SMALLINT` / `INTEGER` at the DB level but
//! surfaced through the domain layer via the
//! [`crate::domain::tenant::model::TenantStatus`] enum and a `u32` depth.
//!
//! Repository implementation and domain-to-entity mapping live in
//! `infra/storage/repo_impl/`.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

// @cpt-begin:cpt-cf-account-management-dbtable-tenants:p1:inst-dbtable-tenants-entity
// `tenants` is declared `no_tenant, resource_col = "id", no_owner,
// no_type` — DB-level subtree clamp engages on the row's own primary
// key via the
// [`InTenantSubtree`](toolkit_security::ScopeFilter::in_tenant_subtree)
// predicate (gears-rust#1813). Compiles to
// `tenants.id IN (SELECT descendant_id FROM tenant_closure
//   WHERE ancestor_id = :root_tenant_id AND barrier = 0)`.
//
// Why `resource_col = "id"` and not `tenant_col = "id"`:
// `pep_properties::RESOURCE_ID` is the semantically clean choice
// because subtree-membership questions on `tenants` are
// identity-based ("the row about which the request is made"), not
// ownership-based. `OWNER_TENANT_ID` would be circular here (a
// tenant's owner tenant is itself); the convention also matches the
// existing `InGroupSubtree` stack where `resource_groups` uses
// `resource_col = "id"`.
//
// Authorization end-to-end is now defence-in-depth: the PDP gate at
// the service layer (DESIGN §4.2) authorizes the caller, and the
// compiled `AccessScope` is forwarded into the repo so the
// secure-extension layer materialises the subtree-clamp JOIN
// against `tenant_closure`. A caller scoped to T1 reading T2 outside
// T1's subtree collapses to `NotFound` at the database, not at a
// hand-rolled in-Rust check.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Scopable)]
#[sea_orm(table_name = "tenants")]
#[secure(no_tenant, resource_col = "id", no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    #[sea_orm(nullable)]
    pub parent_id: Option<Uuid>,
    pub name: String,
    /// Stored as smallint to match the migration's
    /// `CHECK (status IN (0,1,2,3))`; domain `TenantStatus` is the
    /// typed view.
    pub status: i16,
    pub self_managed: bool,
    pub tenant_type_uuid: Uuid,
    pub depth: i32,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    /// Soft-delete tombstone. Populated at the moment `schedule_deletion`
    /// flips the row to `status = Deleted`; cleared on un-delete. Also
    /// doubles as the retention-timer start: the hard-delete sweep
    /// becomes eligible at `deleted_at + retention_window_secs` (with the
    /// scanner-default substituted when the per-row override is NULL).
    #[sea_orm(nullable)]
    pub deleted_at: Option<OffsetDateTime>,
    /// Optional per-tenant override of the gear-default retention
    /// window. Stored as BIGINT seconds (not INTERVAL) so the shape is
    /// portable across `SQLite` / `MySQL` / Postgres.
    #[sea_orm(nullable)]
    pub retention_window_secs: Option<i64>,
    /// Hard-delete worker claim. A non-NULL value means a worker
    /// (retention sweep, provisioning reaper, or the compensation of a
    /// failed creation or bootstrap) atomically claimed the row before
    /// processing it.
    #[sea_orm(nullable)]
    pub claimed_by: Option<Uuid>,
    /// Claim timestamp. Stale-claim TTL evaluates against this column
    /// (not `updated_at`) so worker-liveness detection stays
    /// independent of any future patch path that bumps `updated_at`.
    #[sea_orm(nullable)]
    pub claimed_at: Option<OffsetDateTime>,
    /// Operator-action-required marker for provisioning rows the `IdP`
    /// plugin classified as
    /// [`account_management_sdk::IdpDeprovisionFailure::Terminal`]. Once
    /// stamped, [`scan_stuck_provisioning`](super::super::repo_impl::retention::scan_stuck_provisioning)
    /// filters the row out of the reaper retry loop until an operator
    /// clears the column or hard-deletes the row. Always `None` for
    /// rows in any status other than `Provisioning` (terminal-failure
    /// is a state of the provisioning lifecycle, not a generic flag).
    #[sea_orm(nullable)]
    pub terminal_failure_at: Option<OffsetDateTime>,
    /// Absolute pre-order key. Each UUID from root to self starts with a slash.
    pub path: String,
}
// @cpt-end:cpt-cf-account-management-dbtable-tenants:p1:inst-dbtable-tenants-entity

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

impl Model {
    /// Check the key shape and last link independently of the stored depth.
    pub(crate) fn valid_path(&self) -> bool {
        let Some(path) = self.path.strip_prefix('/') else {
            return false;
        };
        let mut segments = path.rsplit('/');
        let canonical = |s: &str| {
            if s.len() != uuid::fmt::Hyphenated::LENGTH || s.bytes().any(|b| b.is_ascii_uppercase())
            {
                return None;
            }
            Uuid::try_parse_ascii(s.as_bytes()).ok()
        };
        if segments.next().and_then(canonical) != Some(self.id) {
            return false;
        }
        match self.parent_id {
            None => segments.next().is_none(),
            Some(parent) => {
                segments.next().and_then(canonical) == Some(parent)
                    && segments.all(|part| canonical(part).is_some())
            }
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn root() -> Model {
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("stable epoch");
        Model {
            id: Uuid::from_u128(0x10),
            parent_id: None,
            name: "root".into(),
            status: 1,
            self_managed: false,
            tenant_type_uuid: Uuid::from_u128(0x3),
            depth: 0,
            created_at: now,
            updated_at: now,
            deleted_at: None,
            retention_window_secs: None,
            claimed_by: None,
            claimed_at: None,
            terminal_failure_at: None,
            path: format!("/{}", Uuid::from_u128(0x10)),
        }
    }

    #[test]
    fn root_model_has_no_parent_and_depth_zero() {
        let m = root();
        assert!(m.parent_id.is_none());
        assert_eq!(m.depth, 0);
        assert!(m.valid_path());
    }

    #[test]
    fn paths_require_lowercase_hyphenated_uuids_and_single_slashes() {
        let mut child = root();
        let parent = Uuid::from_u128(0x00ab_cdef);
        child.depth = 1;
        child.parent_id = Some(parent);
        let id = child.id;
        child.path = format!("/{parent}/{id}");
        assert!(child.valid_path());
        for path in [
            format!("{parent}/{id}"),
            format!("/{parent}{id}"),
            format!("//{parent}/{id}"),
            format!("/{parent}//{id}"),
            format!("/{parent}/{id}/"),
            format!("/{parent}/{id}").to_ascii_uppercase(),
            format!("/{}/{id}", parent.simple()),
            format!("/bad/{parent}/{id}"),
        ] {
            child.path = path;
            assert!(!child.valid_path());
        }
    }
}

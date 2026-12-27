//! `SeaORM`-backed implementation of [`TenantRepo`].
//!
//! Implementation is split across siblings (`reads`, `lifecycle`,
//! `updates`, `retention`, `integrity`, `helpers`) — each method on the
//! [`TenantRepo`] trait dispatches to a `pub(super)` free function in
//! the matching submodule.

mod clock;
pub mod conversion;
pub(crate) mod helpers;
mod hierarchy_read;
pub(crate) mod integrity;
mod lifecycle;
mod linked_users;
pub mod metadata;
pub mod pending_deprovision;
mod reads;
mod retention;
mod tenant_writers;
mod updates;
pub mod user_group;
pub mod user_group_deletion;
pub mod user_group_grant_mode;
pub mod user_group_membership;
pub mod user_group_reader;
mod user_group_replay;

pub use conversion::ConversionRepoImpl;
pub use hierarchy_read::TenantHierarchyReadAdapter;
pub use linked_users::LinkedUserRepoImpl;
pub use metadata::MetadataRepoImpl;
pub use pending_deprovision::PendingDeprovisionRepoImpl;
pub use user_group::UserGroupRepoImpl;
pub use user_group_deletion::GroupDeletionRepoImpl;
pub use user_group_grant_mode::GrantModeRepoImpl;
pub use user_group_membership::UserGroupMembershipRepoImpl;
pub use user_group_reader::MembershipReadRepoImpl;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::time::Instant;
use toolkit_db::secure::DbConn;
use toolkit_db::{DBProvider, Db};
use toolkit_security::AccessScope;
use uuid::Uuid;

use account_management_sdk::UpdateTenantRequest;
use toolkit_odata::{ODataQuery, Page};

use tenant_writers::TenantWriters;

use crate::domain::after_commit::AfterCommit;
use crate::domain::error::DomainError;
use crate::domain::tenant::closure::ClosureRow;
use crate::domain::tenant::integrity::{IntegrityCategory, Violation};
use crate::domain::tenant::model::{
    ChildCountFilter, NewTenant, TenantAncestorRow, TenantModel, TenantStatus,
};
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::tenant::retention::{
    HardDeleteEligibility, HardDeleteOutcome, TenantProvisioningRow, TenantRetentionRow,
};

/// The database of AM. It is the [`DBProvider`] of the gear, and it knows how
/// many writers its pool can take, see [`tenant_writers`].
///
/// The limits hold among the users of one provider. So a process has one
/// provider, and every repository that writes gets the same one.
pub struct AmDbProvider {
    provider: DBProvider<DomainError>,
    writers: TenantWriters,
}

impl AmDbProvider {
    #[must_use]
    pub fn new(db: Db) -> Self {
        let writers = TenantWriters::of_pool(db.max_connections());
        Self {
            provider: DBProvider::new(db),
            writers,
        }
    }

    /// The same database, and writes that are given up after `longest_write` and
    /// not after a minute. For tests that cannot wait for so long.
    #[must_use]
    pub fn with_longest_write(self, longest_write: Duration) -> Self {
        let writers = self.writers.with_longest_write(longest_write);
        Self { writers, ..self }
    }

    /// The pool, for a transaction that takes no turn. One that takes the write
    /// row of a tenant goes through [`tenant_writers`] and never through this.
    #[must_use]
    pub fn db(&self) -> Db {
        self.provider.db()
    }

    /// A connection for single statements.
    ///
    /// # Errors
    ///
    /// The error of the database, also when the caller is inside a transaction.
    pub fn conn(&self) -> Result<DbConn<'_>, DomainError> {
        self.provider.conn()
    }

    /// Wait until the writes of tenants that have begun are over, also those whose
    /// caller has gone. `false` when some are not at `until`. For the stop of the
    /// process: the audit line of a change belongs to its write. A write that was
    /// given up after its time does not count, although its COMMIT can still hang: its
    /// caller has the answer, and its lines are written.
    pub async fn finish_writes(&self, until: Instant) -> bool {
        self.writers.finish(until).await
    }
}

/// `SeaORM` repository adapter for [`TenantRepo`].
pub struct TenantRepoImpl {
    db: Arc<AmDbProvider>,
}

impl TenantRepoImpl {
    #[must_use]
    pub fn new(db: Arc<AmDbProvider>) -> Self {
        Self { db }
    }

    /// Borrow the underlying provider. Exposed for the integrity
    /// coordinator (`domain::integrity_check::coordinator`) which
    /// needs to construct a [`crate::infra::lease::LeaseManager`]
    /// from the same `Db` the repo writes through, and for
    /// `Gear::post_init`: a process has one [`AmDbProvider`].
    #[must_use]
    pub(crate) fn provider(&self) -> &Arc<AmDbProvider> {
        &self.db
    }
}

#[async_trait]
impl TenantRepo for TenantRepoImpl {
    async fn find_by_id(
        &self,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<TenantModel>, DomainError> {
        reads::find_by_id(self, scope, id).await
    }

    async fn find_platform_root(
        &self,
        scope: &AccessScope,
    ) -> Result<Option<TenantModel>, DomainError> {
        reads::find_platform_root(self, scope).await
    }

    async fn find_many(
        &self,
        scope: &AccessScope,
        ids: &[Uuid],
    ) -> Result<Vec<TenantModel>, DomainError> {
        reads::find_many(self, scope, ids).await
    }

    async fn list_children(
        &self,
        scope: &AccessScope,
        parent_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<TenantModel>, DomainError> {
        reads::list_children(self, scope, parent_id, query).await
    }

    async fn list_descendants(
        &self,
        visible: &AccessScope,
        enumeration: &AccessScope,
        root_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<TenantModel>, DomainError> {
        reads::list_descendants(self, visible, enumeration, root_id, query).await
    }

    async fn ancestor_chains(
        &self,
        scope: &AccessScope,
        root_depth: u32,
        tenant_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<TenantAncestorRow>>, DomainError> {
        reads::ancestor_chains(self, scope, root_depth, tenant_ids).await
    }

    async fn insert_provisioning(
        &self,
        scope: &AccessScope,
        tenant: &NewTenant,
    ) -> Result<TenantModel, DomainError> {
        lifecycle::insert_provisioning(self, scope, tenant).await
    }

    async fn activate_tenant(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        created_at: OffsetDateTime,
        closure_rows: &[ClosureRow],
        idp_metadata: Option<&Value>,
    ) -> Result<TenantModel, DomainError> {
        lifecycle::activate_tenant(
            self,
            scope,
            tenant_id,
            created_at,
            closure_rows,
            idp_metadata,
        )
        .await
    }

    async fn find_idp_metadata(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
    ) -> Result<Option<Value>, DomainError> {
        reads::find_idp_metadata(self, scope, tenant_id).await
    }

    async fn upsert_idp_metadata(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        idp_metadata: Option<&Value>,
    ) -> Result<(), DomainError> {
        lifecycle::upsert_idp_metadata(self, scope, tenant_id, idp_metadata).await
    }

    async fn compensate_provisioning(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        expected_claimed_by: Option<Uuid>,
    ) -> Result<(), DomainError> {
        lifecycle::compensate_provisioning(self, scope, tenant_id, expected_claimed_by).await
    }

    async fn update_tenant_mutable(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        patch: &UpdateTenantRequest,
    ) -> Result<TenantModel, DomainError> {
        updates::update_tenant_mutable(self, scope, tenant_id, patch).await
    }

    async fn set_status(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        self_managed: bool,
        new_status: TenantStatus,
        now: OffsetDateTime,
    ) -> Result<TenantModel, DomainError> {
        updates::set_status(self, scope, tenant_id, self_managed, new_status, now).await
    }

    async fn erase_tenant_name(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<TenantModel, DomainError> {
        updates::erase_tenant_name(self, scope, tenant_id, now).await
    }

    async fn load_ancestor_chain_through_parent(
        &self,
        scope: &AccessScope,
        parent_id: Uuid,
    ) -> Result<Vec<TenantModel>, DomainError> {
        updates::load_ancestor_chain_through_parent(self, scope, parent_id).await
    }

    async fn scan_retention_due(
        &self,
        scope: &AccessScope,
        now: OffsetDateTime,
        default_retention: Duration,
        limit: usize,
    ) -> Result<Vec<TenantRetentionRow>, DomainError> {
        retention::scan_retention_due(self, scope, now, default_retention, limit).await
    }

    async fn claim_provisioning(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        created_at: OffsetDateTime,
        worker_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, DomainError> {
        retention::claim_provisioning(self, scope, tenant_id, created_at, worker_id, now).await
    }

    async fn put_back_provisioning(
        &self,
        scope: &AccessScope,
        tenant: &TenantModel,
        idp_metadata: Option<&Value>,
        worker_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, DomainError> {
        lifecycle::put_back_provisioning(self, scope, tenant, idp_metadata, worker_id, now).await
    }

    async fn clear_retention_claim(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        worker_id: Uuid,
    ) -> Result<(), DomainError> {
        retention::clear_retention_claim(self, scope, tenant_id, worker_id).await
    }

    async fn scan_stuck_provisioning(
        &self,
        scope: &AccessScope,
        now: OffsetDateTime,
        older_than: OffsetDateTime,
        limit: usize,
    ) -> Result<Vec<TenantProvisioningRow>, DomainError> {
        retention::scan_stuck_provisioning(self, scope, now, older_than, limit).await
    }

    async fn count_children(
        &self,
        scope: &AccessScope,
        parent_id: Uuid,
        filter: ChildCountFilter,
    ) -> Result<u64, DomainError> {
        reads::count_children(self, scope, parent_id, filter).await
    }

    async fn count_children_grouped(
        &self,
        scope: &AccessScope,
        parent_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, u64>, DomainError> {
        reads::count_children_grouped(self, scope, parent_ids).await
    }

    async fn count_tenants_by_status(
        &self,
        scope: &AccessScope,
    ) -> Result<Vec<(TenantStatus, bool, u64)>, DomainError> {
        reads::count_tenants_by_status(self, scope).await
    }

    async fn count_closure_rows(&self, scope: &AccessScope) -> Result<u64, DomainError> {
        reads::count_closure_rows(self, scope).await
    }

    async fn schedule_deletion(
        &self,
        scope: &AccessScope,
        id: Uuid,
        deleted_by: Uuid,
        now: OffsetDateTime,
        retention: Option<Duration>,
        after_commit: AfterCommit,
    ) -> Result<TenantModel, DomainError> {
        updates::schedule_deletion(self, scope, id, deleted_by, now, retention, after_commit).await
    }

    async fn check_hard_delete_eligibility(
        &self,
        scope: &AccessScope,
        id: Uuid,
        claimed_by: Uuid,
    ) -> Result<HardDeleteEligibility, DomainError> {
        lifecycle::check_hard_delete_eligibility(self, scope, id, claimed_by).await
    }

    async fn hard_delete_one(
        &self,
        scope: &AccessScope,
        id: Uuid,
        claimed_by: Uuid,
        erasure_seen: bool,
        after_commit: AfterCommit,
    ) -> Result<HardDeleteOutcome, DomainError> {
        lifecycle::hard_delete_one(self, scope, id, claimed_by, erasure_seen, after_commit).await
    }

    async fn mark_provisioning_terminal_failure(
        &self,
        scope: &AccessScope,
        id: Uuid,
        claimed_by: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, DomainError> {
        lifecycle::mark_provisioning_terminal_failure(self, scope, id, claimed_by, now).await
    }

    async fn mark_retention_terminal_failure(
        &self,
        scope: &AccessScope,
        id: Uuid,
        claimed_by: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, DomainError> {
        lifecycle::mark_retention_terminal_failure(self, scope, id, claimed_by, now).await
    }

    async fn is_descendant(
        &self,
        scope: &AccessScope,
        ancestor: Uuid,
        descendant: Uuid,
    ) -> Result<bool, DomainError> {
        reads::is_descendant(self, scope, ancestor, descendant).await
    }

    async fn run_integrity_check(
        &self,
        scope: &AccessScope,
    ) -> Result<Vec<(IntegrityCategory, Violation)>, DomainError> {
        integrity::run_integrity_check(self, scope).await
    }

    async fn repair_derivable_closure_violations(
        &self,
        scope: &AccessScope,
    ) -> Result<crate::domain::tenant::integrity::RepairReport, DomainError> {
        integrity::repair_derivable_closure_violations(self, scope).await
    }
}

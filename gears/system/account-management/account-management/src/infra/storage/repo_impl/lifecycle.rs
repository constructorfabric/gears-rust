//! Tenant-row lifecycle writes that maintain the `tenant_closure`
//! invariant on create/destroy:
//! `insert_provisioning`, `put_back_provisioning`, `activate_tenant`,
//! `compensate_provisioning`, `hard_delete_one`. All transactional
//! writes go through [`super::helpers::with_serializable_retry`] under
//! `SERIALIZABLE` isolation per AC#15.

use std::collections::HashSet;

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter};
use serde_json::Value;
use time::OffsetDateTime;
use toolkit_db::secure::{
    DBRunner, DbTx, ScopeError, SecureDeleteExt, SecureEntityExt, SecureInsertExt,
    SecureInsertManyExt, SecureOnConflict, SecureUpdateExt,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::after_commit::{AfterCommit, CommitOutcome};
use crate::domain::error::DomainError;
use crate::domain::tenant::closure::ClosureRow;
use crate::domain::tenant::model::{NewTenant, TenantModel, TenantStatus, erased_tenant_name};
use crate::domain::tenant::retention::{HardDeleteEligibility, HardDeleteOutcome};
use crate::infra::storage::entity::{
    conversion_requests, pending_user_deprovisions, tenant_closure, tenant_idp_metadata,
    tenant_metadata, tenants, user_group_operations, user_group_write_state,
};

use super::TenantRepoImpl;
use super::helpers::{
    TxError, entity_to_model, id_eq, map_scope_err, map_scope_to_tx, with_serializable_retry,
    with_serializable_retry_in_turn,
};
use super::tenant_writers::TenantWrite;

pub(super) async fn insert_provisioning(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    tenant: &NewTenant,
) -> Result<TenantModel, DomainError> {
    let depth = i32::try_from(tenant.depth).map_err(|_| DomainError::Internal {
        diagnostic: format!("depth overflow: {}", tenant.depth),
        cause: None,
    })?;
    let tenant_id = tenant.id;
    let parent_id = tenant.parent_id;
    let name = tenant.name.clone();
    let self_managed = tenant.self_managed;
    let tenant_type_uuid = tenant.tenant_type_uuid;
    let scope = scope.clone();

    with_serializable_retry(&repo.db, move || {
        let scope = scope.clone();
        let name = name.clone();
        Box::new(move |tx: &DbTx<'_>| {
            Box::pin(async move {
                use sea_orm::ActiveValue;

                // Root insert (`parent_id = None`) skips the parent-active fence:
                // platform-bootstrap's `insert_root_provisioning` is the only
                // caller and the schema enforces single-root via
                // `ck_tenants_root_depth (parent_id IS NULL AND depth = 0)` plus
                // the `ux_tenants_single_root` partial unique index. Child inserts
                // (`parent_id = Some`) re-read the parent in the same TX and reject
                // unless still Active so a concurrent soft-delete cannot commit a
                // deleted parent while a new child is being provisioned.
                //
                // Pre-insert depth fence on the root branch: a malformed root
                // with `depth != 0` would otherwise fall through and surface
                // as `ck_tenants_root_depth` violation classified by the
                // canonical mapping as `Internal` rather than the typed
                // `Validation` the contract promises for hierarchy-shape
                // errors. Fence here so the call site fails loudly with the
                // right category before the round trip.
                if parent_id.is_none() && depth != 0 {
                    return Err(DomainError::Validation {
                        detail: format!("root tenant {tenant_id} must have depth 0 (got {depth})"),
                    }
                    .into());
                }
                if let Some(parent_id) = parent_id {
                    let parent = tenants::Entity::find()
                        .secure()
                        .scope_with(&AccessScope::allow_all())
                        .filter(id_eq(parent_id))
                        .one(tx)
                        .await
                        .map_err(map_scope_to_tx)?
                        .ok_or_else(|| DomainError::Validation {
                            detail: format!("parent tenant {parent_id} not found"),
                        })?;
                    // Pre-insert depth fence on the child branch (mirror of the
                    // root-branch fence above). Without it, a malformed
                    // `depth != parent.depth + 1` would propagate through this
                    // step and only surface in `activate_tenant` as an
                    // `Internal` contract error AFTER the provisioning saga
                    // already advanced (IdP call done, etc.). Reject here as
                    // the typed `Validation` the contract promises for
                    // hierarchy-shape errors.
                    let expected_depth = parent.depth.checked_add(1).ok_or_else(|| {
                        DomainError::Internal {
                            diagnostic: format!(
                                "parent depth overflow while validating child {tenant_id} under {parent_id}"
                            ),
                            cause: None,
                        }
                    })?;
                    if depth != expected_depth {
                        return Err(DomainError::Validation {
                            detail: format!(
                                "child tenant {tenant_id} must have depth {expected_depth} under parent {parent_id} (got {depth})"
                            ),
                        }
                        .into());
                    }
                    if parent.status != TenantStatus::Active.as_smallint() {
                        return Err(DomainError::Validation {
                            detail: format!("parent tenant {parent_id} is not active"),
                        }
                        .into());
                    }
                }

                let now = OffsetDateTime::now_utc();
                let am = tenants::ActiveModel {
                    id: ActiveValue::Set(tenant_id),
                    parent_id: ActiveValue::Set(parent_id),
                    name: ActiveValue::Set(name),
                    status: ActiveValue::Set(TenantStatus::Provisioning.as_smallint()),
                    self_managed: ActiveValue::Set(self_managed),
                    tenant_type_uuid: ActiveValue::Set(tenant_type_uuid),
                    depth: ActiveValue::Set(depth),
                    created_at: ActiveValue::Set(now),
                    updated_at: ActiveValue::Set(now),
                    deleted_at: ActiveValue::Set(None),
                    retention_window_secs: ActiveValue::Set(None),
                    claimed_by: ActiveValue::Set(None),
                    claimed_at: ActiveValue::Set(None),
                    terminal_failure_at: ActiveValue::Set(None),
                };
                // scope_unchecked: INSERT cannot subtree-clamp on a row
                // that does not exist yet; auth runs upstream at the PDP
                // gate. scope_with would compile to ScopeError::Denied for
                // any narrowed scope.
                //
                // Do NOT fold unique-violation into Conflict here: the
                // infra-side classifier routes UV → AlreadyExists downstream.
                let model: tenants::Model = tenants::Entity::insert(am)
                    .secure()
                    .scope_unchecked(&scope)
                    .map_err(map_scope_to_tx)?
                    .exec_with_returning(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                entity_to_model(model).map_err(TxError::Domain)
            })
        })
    })
    .await
}

pub(super) async fn put_back_provisioning(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    tenant: &TenantModel,
    idp_metadata: Option<&Value>,
    worker_id: Uuid,
    now: OffsetDateTime,
) -> Result<bool, DomainError> {
    let depth = i32::try_from(tenant.depth).map_err(|_| DomainError::Internal {
        diagnostic: format!("depth overflow: {}", tenant.depth),
        cause: None,
    })?;
    let scope = scope.clone();
    let tenant = tenant.clone();
    let idp_metadata = idp_metadata.cloned();

    let stored = with_serializable_retry(&repo.db, move || {
        let scope = scope.clone();
        let tenant = tenant.clone();
        let idp_metadata = idp_metadata.clone();
        Box::new(move |tx: &DbTx<'_>| {
            Box::pin(async move {
                use sea_orm::ActiveValue;

                if let Some(parent_id) = tenant.parent_id {
                    let parent = tenants::Entity::find()
                        .secure()
                        .scope_with(&AccessScope::allow_all())
                        .filter(id_eq(parent_id))
                        .one(tx)
                        .await
                        .map_err(map_scope_to_tx)?;
                    if parent.is_none() {
                        return Ok(false);
                    }
                }
                let row = tenants::ActiveModel {
                    id: ActiveValue::Set(tenant.id),
                    parent_id: ActiveValue::Set(tenant.parent_id),
                    name: ActiveValue::Set(tenant.name),
                    status: ActiveValue::Set(TenantStatus::Provisioning.as_smallint()),
                    self_managed: ActiveValue::Set(tenant.self_managed),
                    tenant_type_uuid: ActiveValue::Set(tenant.tenant_type_uuid),
                    depth: ActiveValue::Set(depth),
                    created_at: ActiveValue::Set(tenant.created_at),
                    updated_at: ActiveValue::Set(now),
                    deleted_at: ActiveValue::Set(None),
                    retention_window_secs: ActiveValue::Set(None),
                    claimed_by: ActiveValue::Set(Some(worker_id)),
                    claimed_at: ActiveValue::Set(Some(now)),
                    terminal_failure_at: ActiveValue::Set(None),
                };
                // scope_unchecked: as in `insert_provisioning`.
                tenants::Entity::insert(row)
                    .secure()
                    .scope_unchecked(&scope)
                    .map_err(map_scope_to_tx)?
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                // An upsert: SQLite has no foreign key here, so the saga can
                // have written the metadata after the row was removed.
                write_idp_metadata(tx, &scope, tenant.id, idp_metadata, now)
                    .await
                    .map_err(map_scope_to_tx)?;
                Ok(true)
            })
        })
    })
    .await;
    match stored {
        // The id has a row again, or there is another root.
        Err(DomainError::AlreadyExists { .. }) => Ok(false),
        stored => stored,
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "saga step 3 — defense-in-depth closure validation + status flip + closure insert + IdP-metadata upsert; splitting fragments the SERIALIZABLE retry boundary the helper owns"
)]
pub(super) async fn activate_tenant(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
    created_at: OffsetDateTime,
    closure_rows: &[ClosureRow],
    idp_metadata: Option<&Value>,
) -> Result<TenantModel, DomainError> {
    let rows = closure_rows.to_vec();
    let idp_metadata = idp_metadata.cloned();
    let scope = scope.clone();
    let result = with_serializable_retry(&repo.db, move || {
        let scope = scope.clone();
        let rows = rows.clone();
        let idp_metadata = idp_metadata.clone();
        Box::new(move |tx: &DbTx<'_>| {
            Box::pin(async move {
                use sea_orm::ActiveValue;

                let existing = tenants::Entity::find()
                    .secure()
                    .scope_with(&scope)
                    .filter(id_eq(tenant_id).add(tenants::Column::CreatedAt.eq(created_at)))
                    .one(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .ok_or_else(|| DomainError::NotFound {
                        detail: format!("tenant {tenant_id} not found for activation"),
                        resource: tenant_id.to_string(),
                    })?;

                if existing.status != TenantStatus::Provisioning.as_smallint() {
                    return Err(DomainError::Conflict {
                        detail: format!("tenant {tenant_id} not in provisioning state"),
                    }
                    .into());
                }

                // Refuse activation if a compensation (the reaper, or the
                // bootstrap of another replica) has claimed the row or it
                // is stamped terminal — IdP-side state may already
                // be torn down. The status-flip WHERE clause re-asserts
                // this atomically.
                if existing.claimed_by.is_some() {
                    return Err(DomainError::Conflict {
                        detail: format!(
                            "tenant {tenant_id} has been claimed for compensation; \
                             refusing to activate (saga lost the race)"
                        ),
                    }
                    .into());
                }
                if existing.terminal_failure_at.is_some() {
                    return Err(DomainError::Conflict {
                        detail: format!(
                            "tenant {tenant_id} is parked with terminal_failure_at; \
                             operator action required before activation"
                        ),
                    }
                    .into());
                }

                // Validate closure-slice invariants before flipping
                // status: DB CHECKs catch malformed shapes only after
                // the status commits, leaving a half-active window the
                // integrity classifier flags only retroactively.
                let active_status = TenantStatus::Active.as_smallint();
                if rows.is_empty() {
                    return Err(DomainError::Internal {
                        diagnostic: format!(
                            "activate_tenant received empty closure rows for tenant {tenant_id}"
                        ),
                        cause: None,
                    }
                    .into());
                }
                let self_row_count = rows
                    .iter()
                    .filter(|r| r.ancestor_id == tenant_id && r.descendant_id == tenant_id)
                    .count();
                if self_row_count != 1 {
                    return Err(DomainError::Internal {
                        diagnostic: format!(
                            "activate_tenant closure rows for tenant {tenant_id} contain \
                             {self_row_count} self-row(s); expected exactly one \
                             ({tenant_id},{tenant_id})"
                        ),
                        cause: None,
                    }
                    .into());
                }
                for row in &rows {
                    if row.descendant_id != tenant_id {
                        return Err(DomainError::Internal {
                            diagnostic: format!(
                                "activate_tenant closure row for tenant {tenant_id} has \
                                 descendant_id {} (expected {tenant_id})",
                                row.descendant_id
                            ),
                            cause: None,
                        }
                        .into());
                    }
                    if row.descendant_status != active_status {
                        return Err(DomainError::Internal {
                            diagnostic: format!(
                                "activate_tenant closure row for tenant {tenant_id} carries \
                                 descendant_status {} (expected {active_status} = Active)",
                                row.descendant_status
                            ),
                            cause: None,
                        }
                        .into());
                    }
                    if !matches!(row.barrier, 0 | 1) {
                        return Err(DomainError::Internal {
                            diagnostic: format!(
                                "activate_tenant closure row for tenant {tenant_id} has barrier \
                                 {} (expected 0 or 1)",
                                row.barrier
                            ),
                            cause: None,
                        }
                        .into());
                    }
                    if row.ancestor_id == tenant_id && row.barrier != 0 {
                        return Err(DomainError::Internal {
                            diagnostic: format!(
                                "activate_tenant self-row for tenant {tenant_id} has non-zero \
                                 barrier {} (self-row barrier must be 0 per closure invariant)",
                                row.barrier
                            ),
                            cause: None,
                        }
                        .into());
                    }
                }

                // Coverage check: rows.len() must equal depth + 1 —
                // one self-row plus one (ancestor, child) row per
                // strict ancestor along the parent chain. A short
                // slice would activate a non-root tenant with
                // missing parent / root closure rows, breaking
                // hierarchy reads + barrier propagation; the bug
                // would only surface as integrity-classifier
                // violations after the status flip is durable.
                let expected_count = usize::try_from(existing.depth)
                    .unwrap_or(0)
                    .saturating_add(1);
                if rows.len() != expected_count {
                    return Err(DomainError::Internal {
                        diagnostic: format!(
                            "activate_tenant closure coverage mismatch for tenant {tenant_id} \
                             (depth={}): got {} rows, expected {expected_count} \
                             (one self-row plus one row per strict ancestor)",
                            existing.depth,
                            rows.len()
                        ),
                        cause: None,
                    }
                    .into());
                }

                // Strict-ancestor identity check: every non-self
                // ancestor_id in the input MUST match the parent's
                // existing closure ancestors. Parent is already
                // Active, so its closure rows (`(*, parent_id)`)
                // are populated and visible inside this TX. A
                // mismatch here means the caller built closure_rows
                // off a wrong parent or a stale chain — fail-fast
                // before persisting incorrect ancestry.
                if let Some(parent_id) = existing.parent_id {
                    // Fetch the parent's closure rows (descendant_id =
                    // parent_id). We need both the ancestor set (for the
                    // identity check) and the per-ancestor `barrier`
                    // value (for barrier recomputation below) — never
                    // trust the caller-supplied barriers.
                    let parent_closure_rows = tenant_closure::Entity::find()
                        .secure()
                        // Closure traversal is structural — `tenant_closure`
                        // is declared `no_tenant/no_resource/no_owner/no_type`
                        // so the `InTenantSubtree` predicate has no
                        // resolvable property to clamp against. `allow_all`
                        // is the permanent posture here; authorization for
                        // the tenant being activated is enforced by the
                        // caller (`activate_tenant` is a saga-step gated
                        // by the upstream `provisioning` claim).
                        .scope_with(&AccessScope::allow_all())
                        .filter(
                            Condition::all()
                                .add(tenant_closure::Column::DescendantId.eq(parent_id)),
                        )
                        .all(tx)
                        .await
                        .map_err(map_scope_to_tx)?;
                    let parent_closure_ancestors: HashSet<Uuid> =
                        parent_closure_rows.iter().map(|r| r.ancestor_id).collect();
                    // Strict ancestors of the parent (excluding the
                    // (parent_id, parent_id) self-row, whose barrier is
                    // always 0 by invariant and carries no signal for
                    // child-row barriers).
                    let parent_strict_barriers: std::collections::HashMap<Uuid, i16> =
                        parent_closure_rows
                            .iter()
                            .filter(|r| r.ancestor_id != parent_id)
                            .map(|r| (r.ancestor_id, r.barrier))
                            .collect();
                    let input_strict_ancestors: HashSet<Uuid> = rows
                        .iter()
                        .filter(|r| r.ancestor_id != tenant_id)
                        .map(|r| r.ancestor_id)
                        .collect();
                    if input_strict_ancestors != parent_closure_ancestors {
                        return Err(DomainError::Internal {
                            diagnostic: format!(
                                "activate_tenant strict-ancestor IDs for tenant {tenant_id} do \
                                 not match parent {parent_id}'s closure ancestors (expected {}, \
                                 got {})",
                                parent_closure_ancestors.len(),
                                input_strict_ancestors.len()
                            ),
                            cause: None,
                        }
                        .into());
                    }

                    // Barrier recomputation. The canonical rule (see
                    // `domain::tenant::closure::build_activation_rows`):
                    //   - self-row (ancestor=child)         → barrier = 0
                    //   - ancestor=parent                   → barrier = child.self_managed
                    //   - strict ancestor != parent (A)     → barrier = child.self_managed OR barrier_AP
                    // where `barrier_AP` is the barrier on the parent's
                    // closure row `(A, parent)` already stored in this
                    // TX's snapshot. Recomputing here closes the trust
                    // gap on caller-supplied barrier values: a buggy
                    // saga step or future internal caller could submit
                    // an ancestor row with the wrong barrier and weaken
                    // self-managed boundary enforcement, which would
                    // only surface later as integrity-classifier
                    // findings on already-committed rows.
                    let child_self_managed = existing.self_managed;
                    for row in &rows {
                        let expected = if row.ancestor_id == tenant_id {
                            0_i16
                        } else if row.ancestor_id == parent_id {
                            i16::from(child_self_managed)
                        } else {
                            let parent_barrier = parent_strict_barriers
                                .get(&row.ancestor_id)
                                .copied()
                                .ok_or_else(|| DomainError::Internal {
                                    diagnostic: format!(
                                        "activate_tenant strict ancestor {} for tenant \
                                         {tenant_id} not present in parent {parent_id}'s \
                                         closure (post-identity-check invariant violation)",
                                        row.ancestor_id
                                    ),
                                    cause: None,
                                })?;
                            i16::from(child_self_managed || parent_barrier != 0)
                        };
                        if row.barrier != expected {
                            return Err(DomainError::Internal {
                                diagnostic: format!(
                                    "activate_tenant closure row \
                                     (ancestor={}, descendant={tenant_id}) has barrier {} \
                                     but canonical recomputation yields {expected} \
                                     (child_self_managed={child_self_managed})",
                                    row.ancestor_id, row.barrier
                                ),
                                cause: None,
                            }
                            .into());
                        }
                    }
                } else if rows.iter().any(|r| r.ancestor_id != tenant_id) {
                    // Root tenant has no parent_id; any non-self
                    // ancestor row is a contract violation by
                    // construction (depth=0 → only the self-row
                    // belongs in `rows`).
                    return Err(DomainError::Internal {
                        diagnostic: format!(
                            "activate_tenant root tenant {tenant_id} has strict-ancestor row(s); \
                             root depth is 0 and only the self-row is permitted"
                        ),
                        cause: None,
                    }
                    .into());
                }

                // Flip status -> Active + bump updated_at via SecureUpdateMany.
                // Atomic write-time guard: the WHERE clause includes
                // `status = Provisioning` so a concurrent finalizer
                // / compensator that has already moved the row out
                // of `Provisioning` between our read above and this
                // write produces zero affected rows — we surface it
                // as `Conflict`, not as a false success that would
                // then trip the closure / metadata insert. Pre-read
                // verification stays for a clean error message and
                // for the closure-coverage validation it gates.
                //
                // `claimed_by IS NULL` AND `terminal_failure_at IS
                // NULL` are also re-asserted here as the authoritative
                // fence against a compensation: a worker that
                // claimed the row (or stamped it terminal) between
                // our read and this write produces zero affected
                // rows, and the saga is rolled back to the
                // compensation path instead of publishing an Active
                // tenant whose IdP state has been torn down.
                let now = OffsetDateTime::now_utc();
                let rows_affected = tenants::Entity::update_many()
                    .col_expr(
                        tenants::Column::Status,
                        Expr::value(TenantStatus::Active.as_smallint()),
                    )
                    .col_expr(tenants::Column::UpdatedAt, Expr::value(now))
                    .filter(
                        Condition::all()
                            .add(id_eq(tenant_id))
                            .add(
                                tenants::Column::Status
                                    .eq(TenantStatus::Provisioning.as_smallint()),
                            )
                            .add(tenants::Column::ClaimedBy.is_null())
                            .add(tenants::Column::TerminalFailureAt.is_null()),
                    )
                    .secure()
                    .scope_with(&scope)
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .rows_affected;
                if rows_affected == 0 {
                    return Err(DomainError::Conflict {
                        detail: format!(
                            "tenant {tenant_id} no longer eligible for activation \
                             (concurrent finalizer/compensator or reaper claim/terminal stamp)"
                        ),
                    }
                    .into());
                }

                // Insert closure rows in a single multi-row INSERT.
                // SeaORM `Entity::insert_many` returns the same
                // `Insert<A>` builder the secure wrapper extends,
                // so we keep the secure-execution path while
                // collapsing depth-N RT into one. The closure
                // entity is declared with `no_tenant, no_resource,
                // no_owner, no_type` — closure rows are
                // cross-tenant by definition — so `scope_unchecked`
                // is the appropriate scope mode.
                if !rows.is_empty() {
                    // @cpt-begin:cpt-cf-account-management-algo-tenant-hierarchy-management-closure-maintenance:p1:inst-algo-closmnt-repo-activation-insert
                    let active_models = rows.iter().map(|row| tenant_closure::ActiveModel {
                        ancestor_id: ActiveValue::Set(row.ancestor_id),
                        descendant_id: ActiveValue::Set(row.descendant_id),
                        barrier: ActiveValue::Set(row.barrier),
                        descendant_status: ActiveValue::Set(row.descendant_status),
                    });
                    tenant_closure::Entity::insert_many(active_models)
                        .secure()
                        .scope_unchecked(&scope)
                        .map_err(map_scope_to_tx)?
                        .exec(tx)
                        .await
                        .map_err(map_scope_to_tx)?;
                    // @cpt-end:cpt-cf-account-management-algo-tenant-hierarchy-management-closure-maintenance:p1:inst-algo-closmnt-repo-activation-insert
                }

                // Upsert plugin-private metadata. SQL NULL is the
                // documented "plugin owns no per-tenant state" path
                // (`IdpProvisionResult::metadata = None`); we still write
                // a row so a subsequent `find_idp_metadata` can
                // distinguish "never called" from "called with no
                // payload" if a later contract change wants the
                // distinction.
                //
                // `ON CONFLICT (tenant_id) DO UPDATE` is load-bearing
                // here: the create-child saga now persists the
                // `provision_result.metadata` blob via
                // `upsert_idp_metadata` BEFORE this activation TX
                // opens, so the reaper can recover plugin-private
                // state if `finalize_provisioning` aborts mid-saga.
                // An `INSERT` here would crash on the unique-primary-
                // key constraint when the pre-saga upsert already
                // produced the row. The repeated write inside the
                // SERIALIZABLE TX keeps activation atomic with the
                // status flip (operators observing `find_idp_metadata`
                // after a successful activation see the same value
                // even on a flaky retry).
                write_idp_metadata(tx, &scope, tenant_id, idp_metadata, now)
                    .await
                    .map_err(map_scope_to_tx)?;

                // Re-read so the caller gets a fresh model with the new status.
                let fresh = tenants::Entity::find()
                    .secure()
                    .scope_with(&scope)
                    .filter(id_eq(tenant_id))
                    .one(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .ok_or_else(|| DomainError::Internal {
                        diagnostic: format!("tenant {tenant_id} disappeared after activation"),
                        cause: None,
                    })?;
                entity_to_model(fresh).map_err(TxError::Domain)
            })
        })
    })
    .await?;
    Ok(result)
}

/// Upsert plugin-private metadata for `tenant_id` outside the
/// activation TX so the row is durable even when
/// `finalize_provisioning` aborts before reaching the inline metadata
/// write in [`activate_tenant`]. Called by the create-child saga and
/// platform-bootstrap saga immediately after a successful
/// `provision_tenant` so the provisioning reaper can rebuild a
/// `IdpDeprovisionTenantRequest` carrying the plugin's per-tenant state
/// even if no activation TX ever committed.
///
/// `metadata = None` is the documented "plugin owns no per-tenant
/// state" path (`IdpProvisionResult::metadata = None`); the upsert still
/// writes a row with SQL NULL so `find_idp_metadata` can later
/// distinguish "never called" from "called with no payload" — same
/// invariant the in-TX write preserves.
///
/// This write does NOT run under the SERIALIZABLE activation
/// boundary. That is intentional: activation is the authoritative
/// "tenant became Active" event, but the metadata row is a vendor-
/// state recovery handle that must survive activation failures. The
/// duplicate write inside `activate_tenant` keeps the happy path
/// atomic with the status flip via `ON CONFLICT (tenant_id) DO
/// UPDATE`.
pub(super) async fn upsert_idp_metadata(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
    idp_metadata: Option<&Value>,
) -> Result<(), DomainError> {
    let conn = repo.db.conn()?;
    let now = OffsetDateTime::now_utc();
    write_idp_metadata(&conn, scope, tenant_id, idp_metadata.cloned(), now)
        .await
        .map_err(map_scope_err)
}

/// Insert or replace the plugin-private metadata of a tenant.
async fn write_idp_metadata(
    runner: &impl DBRunner,
    scope: &AccessScope,
    tenant_id: Uuid,
    idp_metadata: Option<Value>,
    now: OffsetDateTime,
) -> Result<(), ScopeError> {
    use sea_orm::ActiveValue;
    let metadata_active = tenant_idp_metadata::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        metadata: ActiveValue::Set(idp_metadata),
        updated_at: ActiveValue::Set(now),
    };
    let mut on_conflict = SecureOnConflict::<tenant_idp_metadata::Entity>::columns([
        tenant_idp_metadata::Column::TenantId,
    ]);
    on_conflict.inner_mut().update_columns([
        tenant_idp_metadata::Column::Metadata,
        tenant_idp_metadata::Column::UpdatedAt,
    ]);
    tenant_idp_metadata::Entity::insert(metadata_active)
        .secure()
        .scope_unchecked(scope)?
        .on_conflict(on_conflict)
        .exec(runner)
        .await?;
    Ok(())
}

pub(super) async fn mark_provisioning_terminal_failure(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
    claimed_by: Uuid,
    now: OffsetDateTime,
) -> Result<bool, DomainError> {
    mark_terminal_failure_with_status(
        repo,
        scope,
        tenant_id,
        claimed_by,
        now,
        TenantStatus::Provisioning,
    )
    .await
}

pub(super) async fn mark_retention_terminal_failure(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
    claimed_by: Uuid,
    now: OffsetDateTime,
) -> Result<bool, DomainError> {
    mark_terminal_failure_with_status(
        repo,
        scope,
        tenant_id,
        claimed_by,
        now,
        TenantStatus::Deleted,
    )
    .await
}

/// Shared body keeps SERIALIZABLE fence + idempotency + claim posture
/// identical across both parking variants; `TenantStatus` is closed so
/// this cannot be abused to park `Active`.
async fn mark_terminal_failure_with_status(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
    claimed_by: Uuid,
    now: OffsetDateTime,
    status: TenantStatus,
) -> Result<bool, DomainError> {
    // System-actor path; same `allow_all` posture as
    // `compensate_provisioning` and `hard_delete_one`. Whichever
    // pipeline calls in already ran a PEP-equivalent gate at scan
    // time (the row was claimed by this worker), and the marker
    // write itself is a structural state transition not a
    // tenant-scoped operation.
    let _ = scope;
    let conn = repo.db.conn()?;
    let res = tenants::Entity::update_many()
        .col_expr(tenants::Column::TerminalFailureAt, Expr::value(Some(now)))
        .filter(
            Condition::all()
                .add(tenants::Column::Id.eq(tenant_id))
                // Idempotency fence: only stamp `terminal_failure_at`
                // when it is NULL. Without this, the same worker
                // re-running the mark on an already-marked row would
                // rewrite the original timestamp — an operator
                // looking at `terminal_failure_at` as the
                // first-classified-as-terminal moment would see the
                // most recent retry instead. Returning
                // `rows_affected == 0` (treated by the caller as
                // `Ok(false)`) on the no-op retry is acceptable: the
                // scan filter excludes terminal-marked rows, so this
                // path is only reachable from a tight scan/mark race
                // and the row IS already parked.
                .add(tenants::Column::TerminalFailureAt.is_null())
                // Claim fence: only the worker that scan-claimed
                // the row can mark it. A peer that took over after
                // a TTL-expired stale claim would already see the
                // marker in its own scan filter and skip; the fence
                // here just refuses a stale write from this worker
                // if it lost the claim.
                .add(tenants::Column::ClaimedBy.eq(claimed_by))
                // Status fence: a parallel finalizer that flipped
                // the row out of the expected status between this
                // worker's IdP round-trip / cascade-hook step and
                // this UPDATE must NOT be relabeled as terminal
                // failure — that row is no longer ours.
                .add(tenants::Column::Status.eq(status.as_smallint())),
        )
        .secure()
        // System-actor terminal-failure write (retention reaper);
        // permanent `allow_all` — no caller scope flows here. The
        // `InTenantSubtree` predicate has no role on this path because
        // the retention pipeline is system-initiated and operates on
        // every `provisioning` row regardless of tenant subtree.
        .scope_with(&AccessScope::allow_all())
        .exec(&conn)
        .await
        .map_err(map_scope_err)?;
    Ok(res.rows_affected > 0)
}

pub(super) async fn compensate_provisioning(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
    expected_claimed_by: Option<Uuid>,
) -> Result<(), DomainError> {
    // Same `allow_all` posture as `hard_delete_one`: this method is
    // called by the provisioning-reaper / saga-compensation path,
    // both of which operate as `actor=system`. A narrowed caller
    // scope on the existence read could mask a real `Provisioning`
    // row as `None` and silently fast-path to `Ok(())` (the
    // already-gone branch) while the row stays in the DB.
    let _ = scope;
    with_serializable_retry(&repo.db, move || {
        Box::new(move |tx: &DbTx<'_>| {
            Box::pin(async move {
                let existing = tenants::Entity::find()
                    .secure()
                    // System-actor compensation path (retention reaper /
                    // saga abort); permanent `allow_all`. A narrowed
                    // caller scope here would mask a real `Provisioning`
                    // row as `None` and silently fast-path to `Ok(())`
                    // while the row stays in the DB.
                    .scope_with(&AccessScope::allow_all())
                    .filter(id_eq(tenant_id))
                    .one(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                match existing {
                    Some(row) if row.status == TenantStatus::Provisioning.as_smallint() => {
                        // Atomic write-time guards (per the trait
                        // contract on `compensate_provisioning`):
                        //
                        // * `status = Provisioning` mirrors
                        //   `activate_tenant`: a concurrent finalizer
                        //   that flipped the row to `Active` between
                        //   the read above and this delete must
                        //   produce zero affected rows — we MUST
                        //   refuse rather than silently succeed.
                        // * `claimed_by` fence (per
                        //   `expected_claimed_by`): keeps the saga's
                        //   no-claim path from racing a peer reaper
                        //   that already claimed the row, and keeps
                        //   worker A from erasing the parked work of
                        //   worker B after A's IdP call exceeded
                        //   `RETENTION_CLAIM_TTL`.
                        // * `terminal_failure_at IS NULL` keeps the
                        //   compensable path from silently erasing a
                        //   row a peer already classified as
                        //   operator-action-required.
                        let mut filter = Condition::all()
                            .add(tenants::Column::Id.eq(tenant_id))
                            .add(
                                tenants::Column::Status
                                    .eq(TenantStatus::Provisioning.as_smallint()),
                            )
                            .add(tenants::Column::TerminalFailureAt.is_null());
                        filter = match expected_claimed_by {
                            Some(worker_id) => filter.add(tenants::Column::ClaimedBy.eq(worker_id)),
                            None => filter.add(tenants::Column::ClaimedBy.is_null()),
                        };
                        let rows_affected = tenants::Entity::delete_many()
                            .filter(filter)
                            .secure()
                            // System-actor compensation delete; same
                            // posture as the existence read above.
                            .scope_with(&AccessScope::allow_all())
                            .exec(tx)
                            .await
                            .map_err(map_scope_to_tx)?
                            .rows_affected;
                        if rows_affected == 0 {
                            return Err(DomainError::Conflict {
                                detail: format!(
                                    "refusing to compensate: tenant {tenant_id} no longer \
                                     eligible at delete (concurrent finalizer / peer-reaper \
                                     claim or terminal stamp)"
                                ),
                            }
                            .into());
                        }
                        // Explicit `tenant_idp_metadata` cleanup. The
                        // saga's pre-activation `upsert_idp_metadata`
                        // call writes this row BEFORE the
                        // `Provisioning → Active` flip, so a saga that
                        // never reached activation leaves a row that
                        // outlives its parent tenant. On Postgres the
                        // FK + `ON DELETE CASCADE` declared in m0004
                        // hides the leak; on SQLite, which enforces
                        // foreign keys too, the migration declares
                        // none for this table, so without this
                        // explicit DELETE every clean SQLite
                        // compensation orphans a metadata row. Same
                        // pattern + rationale as
                        // `hard_delete_one`'s explicit DELETE on the
                        // retention path.
                        tenant_idp_metadata::Entity::delete_many()
                            .filter(
                                Condition::all()
                                    .add(tenant_idp_metadata::Column::TenantId.eq(tenant_id)),
                            )
                            .secure()
                            .scope_with(&AccessScope::allow_all())
                            .exec(tx)
                            .await
                            .map_err(map_scope_to_tx)?;
                        Ok(())
                    }
                    Some(_) => Err(DomainError::Conflict {
                        detail: format!(
                            "refusing to compensate: tenant {tenant_id} not in provisioning state"
                        ),
                    }
                    .into()),
                    None => Ok(()),
                }
            })
        })
    })
    .await
}

/// Read-only preflight that mirrors the in-tx eligibility checks of
/// [`hard_delete_one`] without taking row locks or running any
/// writes. The retention pipeline calls this BEFORE running cascade
/// hooks + `IdP` `deprovision_tenant`, so a row that is in fact
/// deferred (parent with live child, status drifted, claim lost)
/// short-circuits before any external side effect fires.
///
/// The check is intentionally racy — it does not hold a lock between
/// SELECT and the subsequent `hard_delete_one` invocation. In well-
/// formed deployments the race is unreachable: `schedule_deletion`
/// rejects soft-delete on parents with live children under
/// SERIALIZABLE, and `create_tenant` rejects under a `Deleted` parent.
/// `hard_delete_one`'s in-tx defense-in-depth still rejects on a lost
/// race, and the next-tick retry recovers via the
/// `IdpDeprovisionFailure::NotFound` → `IdpUnsupported` path.
///
/// Reads run under `allow_all` for the same reason as
/// [`hard_delete_one`]: a narrowed caller scope could mask a
/// child row outside the scope and yield a false `Eligible`.
pub(super) async fn check_hard_delete_eligibility(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    id: Uuid,
    claimed_by: Uuid,
) -> Result<HardDeleteEligibility, DomainError> {
    let _ = scope;
    let conn = repo.db.conn()?;
    let existing = tenants::Entity::find()
        .secure()
        // Preflight runs as system-actor (retention reaper); permanent
        // `allow_all` — narrowing would mask a real row as `None` and
        // mis-report `NotEligible`.
        .scope_with(&AccessScope::allow_all())
        .filter(id_eq(id))
        .one(&conn)
        .await
        .map_err(map_scope_err)?;
    let Some(row) = existing else {
        // Row already gone — preflight reports `NotEligible` so the
        // caller's metric ladder doesn't conflate "vanished mid-tick"
        // with "cleaned via this tick". `hard_delete_one`'s own
        // already-gone fast-path returns `Cleaned` if our caller does
        // proceed, but the preflight gate is a separate signal.
        return Ok(HardDeleteEligibility::NotEligible);
    };
    if row.status != TenantStatus::Deleted.as_smallint() || row.deleted_at.is_none() {
        return Ok(HardDeleteEligibility::NotEligible);
    }
    if row.claimed_by != Some(claimed_by) {
        // Claim lost (TTL expired between scan and finalize, or a
        // peer worker took over). Skip — whoever currently holds the
        // claim will drive teardown.
        return Ok(HardDeleteEligibility::NotEligible);
    }
    let children = tenants::Entity::find()
        .secure()
        // Structural child-existence check on `tenants.parent_id`.
        // Permanent `allow_all` — a narrowed scope could silently
        // collapse the COUNT to zero (a child outside the scope is
        // invisible) and let the hard-delete proceed, orphaning
        // descendants.
        .scope_with(&AccessScope::allow_all())
        .filter(Condition::all().add(tenants::Column::ParentId.eq(id)))
        .count(&conn)
        .await
        .map_err(map_scope_err)?;
    if children > 0 {
        return Ok(HardDeleteEligibility::DeferredChildPresent);
    }
    Ok(HardDeleteEligibility::Eligible)
}

/// The user groups that a tenant still had at its hard deletion, and their members.
struct LeftGroups {
    groups: u64,
    members: u64,
}

impl LeftGroups {
    /// The soft deletion should have refused such a tenant. So a replica that does not
    /// know user groups has deleted it, and nobody has asked the grant authority whether
    /// a group has a role.
    fn report(&self, tenant_id: Uuid, commit: CommitOutcome) {
        let Self { groups, members } = *self;
        if groups == 0 && members == 0 {
            return;
        }
        tracing::warn!(
            target: "am.retention",
            %tenant_id,
            groups,
            members,
            outcome = commit.as_str(),
            "a deleted tenant still had user groups, and they were removed with it; the grant \
             authority was not asked about their roles"
        );
    }
}

pub(super) async fn hard_delete_one(
    repo: &TenantRepoImpl,
    scope: &AccessScope,
    id: Uuid,
    claimed_by: Uuid,
    erasure_seen: bool,
    after_commit: AfterCommit,
) -> Result<HardDeleteOutcome, DomainError> {
    // The trait keeps `scope` for symmetry with other write methods,
    // but every read/write inside the hard-delete TX runs under
    // `allow_all` (see in-tx comments). Suppress the unused-binding
    // warning explicitly so the contract remains visible.
    let _ = scope;
    // The outcome, and what the tenant still had if this transaction has removed it.
    let deletion = move || -> TenantWrite<_> {
        Box::new(move |tx: &DbTx<'_>| {
            Box::pin(async move {
                // The entire hard-delete path runs with `allow_all`:
                // the retention scheduler is the only legitimate caller
                // and it operates as `actor=system` per
                // `dod-audit-contract`. A narrowed caller scope on the
                // existence read could turn a live tenant into
                // `Cleaned` (idempotent fast-path) without ever
                // touching the row, leading to silently-orphaned
                // descendants. The scoped `tenants` find / delete
                // calls below match this rationale.
                let existing = tenants::Entity::find()
                    .secure()
                    // Retention-pipeline / system-actor path; permanent
                    // `allow_all`. Narrowing here would turn a live
                    // tenant into a `Cleaned` fast-path response without
                    // touching the row.
                    .scope_with(&AccessScope::allow_all())
                    .filter(id_eq(id))
                    .one(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                let Some(row) = existing else {
                    // Row already gone — treat as cleaned for idempotency.
                    return Ok((HardDeleteOutcome::Cleaned, None));
                };
                if row.status != TenantStatus::Deleted.as_smallint() || row.deleted_at.is_none() {
                    return Ok((HardDeleteOutcome::NotEligible, None));
                }
                // Claim fence carried through the final delete. The
                // preflight (`check_hard_delete_eligibility`) verified
                // the claim before hooks + IdP fired, but that work
                // can stretch past `RETENTION_CLAIM_TTL`; if a peer
                // reaper reclaimed the row in the interval, we MUST
                // NOT proceed — otherwise both workers race the DB
                // teardown and the second cascade-hook / IdP call
                // becomes a duplicate (a real bug for non-idempotent
                // hooks).
                if row.claimed_by != Some(claimed_by) {
                    return Ok((HardDeleteOutcome::NotEligible, None));
                }
                // Erasure fence. An erasure that committed after the
                // pipeline checked the name (its own delivery may have
                // failed, leaving the client's retry as the only other
                // path) would otherwise lose its event with the row.
                // Defer: the next tick delivers `TenantErased` first.
                if !erasure_seen && row.name == erased_tenant_name(id) {
                    return Ok((HardDeleteOutcome::CascadeRetryable, None));
                }

                // In-tx child-existence guard. If any row (including
                // Deleted children that haven't been reclaimed yet)
                // still names this tenant as parent, defer.
                //
                // Uses `allow_all` for the same reason the closure +
                // metadata deletes below do: a narrow caller scope
                // could silently make this count return 0 (the
                // `tenants` entity is scoped on `id`, so a child
                // outside the caller's scope is invisible) and we
                // would proceed with the hard-delete, orphaning the
                // descendants. The retention pipeline already calls
                // with `allow_all`; this just removes the latent
                // footgun for any future caller that doesn't.
                let children = tenants::Entity::find()
                    .secure()
                    // Structural child-existence guard; permanent
                    // `allow_all` — same orphan-on-narrow rationale as
                    // `check_hard_delete_eligibility`.
                    .scope_with(&AccessScope::allow_all())
                    .filter(Condition::all().add(tenants::Column::ParentId.eq(id)))
                    .count(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                if children > 0 {
                    return Ok((HardDeleteOutcome::DeferredChildPresent, None));
                }

                // Before any delete, because the confirmation of a user
                // deletion can still run in this tenant: it takes this row
                // first and the records, members and groups after it, and in
                // another order each of the two could wait for the other.
                super::tenant_writers::lock_tenant_writes(tx, id).await?;

                // Closure rows first (FK cascades would do this on
                // Postgres, but we clear explicitly to remain
                // dialect-portable). `allow_all` because the closure
                // entity is `no_tenant/no_resource/no_owner/no_type` —
                // see `update_tenant_mutable` for the full rationale.
                // The retention pipeline calls `hard_delete_one` with
                // `allow_all` today, so this also future-proofs the
                // method against any caller that might pass a
                // narrowed scope.
                // @cpt-begin:cpt-cf-account-management-algo-tenant-hierarchy-management-closure-maintenance:p1:inst-algo-closmnt-repo-hard-delete
                tenant_closure::Entity::delete_many()
                    .filter(
                        Condition::any()
                            .add(tenant_closure::Column::AncestorId.eq(id))
                            .add(tenant_closure::Column::DescendantId.eq(id)),
                    )
                    .secure()
                    // Closure cleanup; `tenant_closure` is
                    // `no_tenant/no_resource/no_owner/no_type` so no
                    // `InTenantSubtree` clamp exists for this entity.
                    // Permanent `allow_all`.
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                // @cpt-end:cpt-cf-account-management-algo-tenant-hierarchy-management-closure-maintenance:p1:inst-algo-closmnt-repo-hard-delete

                // Public-metadata rows next. SQLite enforces foreign keys
                // here like Postgres does: the driver switches
                // `PRAGMA foreign_keys` on for each connection. So the
                // `ON DELETE CASCADE` of `tenant_metadata` in
                // `m0001_initial_schema` would remove them too. They are
                // deleted explicitly, like the rows of the tables whose
                // SQLite form has no foreign key, so that this function shows
                // everything that goes with a tenant. `allow_all` matches the
                // rest of the hard-delete path so a narrow caller scope cannot
                // silently leave metadata rows behind.
                tenant_metadata::Entity::delete_many()
                    .filter(Condition::all().add(tenant_metadata::Column::TenantId.eq(id)))
                    .secure()
                    // Permanent `allow_all`, see above.
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;

                // Plugin-private metadata next. On SQLite
                // `m0004_create_conversion_requests` declares no foreign key
                // for this table, so without an explicit DELETE its rows would
                // stay there.
                tenant_idp_metadata::Entity::delete_many()
                    .filter(Condition::all().add(tenant_idp_metadata::Column::TenantId.eq(id)))
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;

                // The records of user deletions next. They outlive their
                // purpose once the tenant is gone (neither `delete_user` nor
                // the sweep works in a deleted tenant). On SQLite
                // `m0009_create_pending_user_deprovisions` declares no foreign
                // key either.
                pending_user_deprovisions::Entity::delete_many()
                    .filter(
                        Condition::all().add(pending_user_deprovisions::Column::TenantId.eq(id)),
                    )
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;

                // The stored answers and unfinished operations of the tenant's
                // user groups next. On SQLite
                // `m0011_create_user_group_operations` declares no cascade.
                user_group_operations::Entity::delete_many()
                    .filter(Condition::all().add(user_group_operations::Column::TenantId.eq(id)))
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;

                // The row that orders the tenant's user-group writes next. On
                // SQLite `m0010_create_user_groups` declares no cascade for it.
                user_group_write_state::Entity::delete_many()
                    .filter(Condition::all().add(user_group_write_state::Column::TenantId.eq(id)))
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;

                // The members of the user groups next, because they reference
                // the groups without a cascade.
                let members =
                    crate::infra::storage::entity::user_group_memberships::Entity::delete_many()
                        .secure()
                        .scope_with(&AccessScope::for_tenant(id))
                        .exec(tx)
                        .await
                        .map_err(map_scope_to_tx)?;

                // The user groups themselves next. AM refuses to delete a
                // tenant that has one, but a replica from before user groups
                // existed (a rolling update, or a rollback of the binary) does
                // not look at them. The groups reference the tenant without a
                // cascade, so a group that is left over would make every tick
                // fail here, after the hooks and the IdP calls ran again.
                //
                // The rows of `user_group_removals` go with their group, by the
                // cascade of `m0012_create_user_group_memberships`, on SQLite
                // too. No other statement here deletes them.
                let groups = crate::infra::storage::entity::user_groups::Entity::delete_many()
                    .secure()
                    .scope_with(&AccessScope::for_tenant(id))
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;

                // Conversion-request rows next. Both `tenant_id` and
                // `parent_id` carry an `ON DELETE CASCADE` FK to
                // `tenants.id` in `m0004_create_conversion_requests`,
                // on both databases. An explicit
                // DELETE here mirrors the cascade on both columns
                // (the tenant being removed may appear as either the
                // converting tenant or the parent side of a request),
                // for the same reason as for `tenant_metadata` above.
                // `allow_all` because
                // this is the system-actor hard-delete sweep — even
                // though `conversion_requests` is now declared
                // `Scopable(tenant_col = "tenant_id", resource_col =
                // "id")` (since the InTenantSubtree clamp landed),
                // the cascade-cleanup path MUST NOT be subtree-clamped:
                // it deletes rows on BOTH the tenant-side
                // (`tenant_id = id`) AND the parent-side
                // (`parent_id = id`) of the converting relationship,
                // and the parent-side rows live outside the clamped
                // subtree by construction (the parent is the ancestor).
                // System-actor + `allow_all` is the right posture; do
                // NOT switch to caller scope here.
                conversion_requests::Entity::delete_many()
                    .filter(
                        Condition::any()
                            .add(conversion_requests::Column::TenantId.eq(id))
                            .add(conversion_requests::Column::ParentId.eq(id)),
                    )
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;

                // Tenant row — same `allow_all` rationale as the
                // existence read at the top of the function.
                tenants::Entity::delete_many()
                    .filter(id_eq(id))
                    .secure()
                    // Tenant row delete (system-actor); same posture
                    // as the existence read above.
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                let left = LeftGroups {
                    groups: groups.rows_affected,
                    members: members.rows_affected,
                };
                Ok((HardDeleteOutcome::Cleaned, Some(left)))
            })
        })
    };
    let audit = move |(_, removed): &(HardDeleteOutcome, Option<LeftGroups>), commit| {
        if let Some(left) = removed {
            left.report(id, commit);
            after_commit(commit);
        }
    };
    // The transaction waits for the write row of the tenant. Without a turn in
    // time the tenant stays, and a later tick tries again.
    let (outcome, _) = with_serializable_retry_in_turn(&repo.db, id, deletion, audit).await?;
    Ok(outcome)
}

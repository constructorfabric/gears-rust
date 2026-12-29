//! `SeaORM`-backed implementation of [`ConversionRepo`].
//!
//! Mirrors the conventions established by the sibling [`TenantRepoImpl`]
//! splits ([`reads`], [`lifecycle`], [`retention`]): every method on the
//! [`ConversionRepo`] trait is dispatched to a free function in this
//! gear, all reads / mutations go through `SecureORM` against the
//! `conversion_requests` entity. The entity declares
//! `Scopable(tenant_col = "tenant_id", resource_col = "id", no_owner,
//! no_type)`, so a caller-bound `AccessScope` compiles into a real
//! DB-level clamp on `tenant_id` (and / or `id` once a future PDP
//! emits `InTenantSubtree(RESOURCE_ID, …)`); the
//! [`crate::domain::conversion::service::ConversionService`] builds
//! the right shape per caller side (`for_tenant(child_id)` for child-
//! side, `InTenantSubtree(OWNER_TENANT_ID, parent_id, respect_barriers
//! = false)` for parent-side counterparty / inbound listings, with
//! barrier penetration because the dual-consent flows must surface
//! conversions targeting self-managed children whose closure barrier
//! is `1`). INSERT paths call `scope_unchecked` since Scopable INSERT-
//! time clamps are not the right model for inserts. DB errors flow
//! through the canonical-mapping classifier so domain code never sees
//! a raw `DbErr`.
//!
//! Two repo-specific behaviours are pinned here:
//!
//! * `insert_pending` re-checks that the tenant is still `Active` in the
//!   INSERT's SERIALIZABLE transaction, detects the partial-unique
//!   violation on `ux_conversion_requests_pending` (single pending row
//!   per tenant) and re-reads the existing pending row to surface
//!   [`DomainError::PendingExists`] with the existing request id. Other
//!   DB errors funnel through `classify_db_err_to_domain` like the
//!   tenant repo.
//! * Each `transition_pending_to_*` is a single guarded `UPDATE …
//!   WHERE id = ? AND status = pending AND deleted_at IS NULL`. On
//!   `rows_affected == 0` the impl re-reads the row to distinguish
//!   [`DomainError::NotFound`] from [`DomainError::AlreadyResolved`]
//!   per the trait contract.
//!
//! [`reads`]: crate::infra::storage::repo_impl::reads
//! [`lifecycle`]: crate::infra::storage::repo_impl::lifecycle
//! [`retention`]: crate::infra::storage::repo_impl::retention
//! [`TenantRepoImpl`]: crate::infra::storage::repo_impl::TenantRepoImpl
//! [`ConversionRepo`]: crate::domain::conversion::repo::ConversionRepo

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bigdecimal::BigDecimal;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, Condition, EntityTrait, Order, QueryFilter};
use time::OffsetDateTime;
use toolkit_db::odata::sea_orm_filter::{
    FieldToColumn, LimitCfg, ODataFieldMapping, PaginateOdataTryError, paginate_odata_try,
};
use toolkit_db::secure::{
    DbTx, ScopeError, SecureEntityExt, SecureInsertExt, SecureUpdateExt, is_unique_violation,
};
use toolkit_odata::filter::{FilterOp, ODataValue};
use toolkit_odata::{ODataQuery, Page, SortDir};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::conversion::model::{
    ConversionRequest, ConversionSide, ConversionStatus, NewConversionRequest, TargetMode,
};
use crate::domain::conversion::query::ConversionRequestFilterField;
use crate::domain::conversion::repo::{ApplyConversionApprovalInput, ConversionRepo};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::infra::storage::entity::{conversion_requests, tenant_closure, tenants};

use super::AmDbProvider;
use super::helpers::{TxError, map_scope_err, map_scope_to_tx, with_serializable_retry};

/// `SeaORM` repository adapter for [`ConversionRepo`].
///
/// Decision rule: separate struct from [`TenantRepoImpl`] because
/// `ConversionRepo` is a disjoint trait — the trait surfaces are
/// independent and sharing storage of [`AmDbProvider`] is enough; no
/// shared state would benefit from a single adapter struct.
///
/// The repo carries no domain-rule dependencies. Type compatibility
/// is enforced by `ConversionService::approve` BEFORE the apply TX
/// opens; the repo only honours the TX-side TOCTOU guard on
/// `tenants.tenant_type_uuid` declared on
/// [`crate::domain::conversion::repo::ApplyConversionApprovalInput`].
pub struct ConversionRepoImpl {
    db: Arc<AmDbProvider>,
}

impl ConversionRepoImpl {
    /// Build a new repo adapter over the shared AM DB provider.
    #[must_use]
    pub const fn new(db: Arc<AmDbProvider>) -> Self {
        Self { db }
    }
}

// ---------------------------------------------------------------------------
// Mapping helpers
// ---------------------------------------------------------------------------

/// Lift a [`conversion_requests::Model`] row into the domain
/// [`ConversionRequest`]. Translates the `SMALLINT`-encoded enums into
/// their typed forms.
///
/// Schema-vs-domain drift trips `Internal` — `CHECK` on `m0004`
/// prevents this at write time.
fn entity_to_conversion(row: conversion_requests::Model) -> Result<ConversionRequest, DomainError> {
    let status =
        ConversionStatus::from_smallint(row.status).ok_or_else(|| DomainError::Internal {
            diagnostic: format!(
                "conversion_requests.status out-of-domain value: {}",
                row.status
            ),
            cause: None,
        })?;
    let initiator_side =
        ConversionSide::from_smallint(row.initiator_side).ok_or_else(|| DomainError::Internal {
            diagnostic: format!(
                "conversion_requests.initiator_side out-of-domain value: {}",
                row.initiator_side
            ),
            cause: None,
        })?;
    let target_mode =
        TargetMode::from_smallint(row.target_mode).ok_or_else(|| DomainError::Internal {
            diagnostic: format!(
                "conversion_requests.target_mode out-of-domain value: {}",
                row.target_mode
            ),
            cause: None,
        })?;
    Ok(ConversionRequest {
        id: row.id,
        tenant_id: row.tenant_id,
        parent_id: row.parent_id,
        child_tenant_name: row.child_tenant_name,
        initiator_side,
        target_mode,
        status,
        requested_by: row.requested_by,
        approved_by: row.approved_by,
        cancelled_by: row.cancelled_by,
        rejected_by: row.rejected_by,
        requested_at: row.requested_at,
        resolved_at: row.resolved_at,
        expires_at: row.expires_at,
        deleted_at: row.deleted_at,
        requested_comment: row.requested_comment,
        approved_comment: row.approved_comment,
        cancelled_comment: row.cancelled_comment,
        rejected_comment: row.rejected_comment,
    })
}

/// Build a `Condition` matching a conversion-request row by id while
/// excluding soft-deleted rows. Used by the read paths and the re-read
/// step that follows every guarded transition UPDATE.
fn id_eq_alive(id: Uuid) -> Condition {
    Condition::all()
        .add(conversion_requests::Column::Id.eq(id))
        .add(conversion_requests::Column::DeletedAt.is_null())
}

/// `OData` mapper for `conversion_requests`. Maps the public filter
/// fields ([`ConversionRequestFilterField`]) onto the underlying
/// `SeaORM` columns and surfaces cursor values for `paginate_odata`'s
/// tiebreaker logic. Mirrors the
/// [`super::reads::TenantODataMapper`] / [`super::metadata::MetadataODataMapper`]
/// patterns.
///
/// Field-name aliasing pinned here (the public `OData` field name does
/// not always match the storage column name):
///
/// * `created_at` -> `conversion_requests.requested_at`
/// * `updated_at` -> `conversion_requests.resolved_at`
///
/// All other fields map identifier-for-identifier.
struct ConversionRequestODataMapper;

impl FieldToColumn<ConversionRequestFilterField> for ConversionRequestODataMapper {
    type Column = conversion_requests::Column;

    fn map_field(field: ConversionRequestFilterField) -> conversion_requests::Column {
        match field {
            ConversionRequestFilterField::Id => conversion_requests::Column::Id,
            ConversionRequestFilterField::TenantId => conversion_requests::Column::TenantId,
            ConversionRequestFilterField::ParentId => conversion_requests::Column::ParentId,
            ConversionRequestFilterField::Status => conversion_requests::Column::Status,
            ConversionRequestFilterField::TargetMode => conversion_requests::Column::TargetMode,
            ConversionRequestFilterField::InitiatorSide => {
                conversion_requests::Column::InitiatorSide
            }
            ConversionRequestFilterField::RequestedBy => conversion_requests::Column::RequestedBy,
            ConversionRequestFilterField::CreatedAt => conversion_requests::Column::RequestedAt,
            ConversionRequestFilterField::ExpiresAt => conversion_requests::Column::ExpiresAt,
            ConversionRequestFilterField::UpdatedAt => conversion_requests::Column::ResolvedAt,
        }
    }

    /// Translate the wire-side enum strings (`status`, `target_mode`,
    /// `initiator_side`) to the storage `SMALLINT` ordinal. Only
    /// membership operators are admissible; ordered comparisons would
    /// silently fall back to the hidden numeric ordinal.
    fn map_value(
        field: ConversionRequestFilterField,
        op: FilterOp,
        value: &ODataValue,
    ) -> Result<ODataValue, String> {
        match (field, value) {
            (ConversionRequestFilterField::Status, ODataValue::String(s)) => {
                reject_ordered(op, "status")?;
                let code = match s.as_str() {
                    "pending" => ConversionStatus::Pending.as_smallint(),
                    "approved" => ConversionStatus::Approved.as_smallint(),
                    "cancelled" => ConversionStatus::Cancelled.as_smallint(),
                    "rejected" => ConversionStatus::Rejected.as_smallint(),
                    "expired" => ConversionStatus::Expired.as_smallint(),
                    other => {
                        return Err(format!(
                            "invalid `status` value '{other}'; expected one of \
                             'pending', 'approved', 'cancelled', 'rejected', 'expired'"
                        ));
                    }
                };
                Ok(ODataValue::Number(BigDecimal::from(i64::from(code))))
            }
            (ConversionRequestFilterField::TargetMode, ODataValue::String(s)) => {
                reject_ordered(op, "target_mode")?;
                let code = match s.as_str() {
                    "managed" => TargetMode::Managed.as_smallint(),
                    "self_managed" => TargetMode::SelfManaged.as_smallint(),
                    other => {
                        return Err(format!(
                            "invalid `target_mode` value '{other}'; expected \
                             'managed' or 'self_managed'"
                        ));
                    }
                };
                Ok(ODataValue::Number(BigDecimal::from(i64::from(code))))
            }
            (ConversionRequestFilterField::InitiatorSide, ODataValue::String(s)) => {
                reject_ordered(op, "initiator_side")?;
                let code = match s.as_str() {
                    "child" => ConversionSide::Child.as_smallint(),
                    "parent" => ConversionSide::Parent.as_smallint(),
                    other => {
                        return Err(format!(
                            "invalid `initiator_side` value '{other}'; expected \
                             'child' or 'parent'"
                        ));
                    }
                };
                Ok(ODataValue::Number(BigDecimal::from(i64::from(code))))
            }
            _ => Ok(value.clone()),
        }
    }

    /// Reject `$orderby` on the categorical enum columns: wire is
    /// alphabetical, storage is numeric, no consistent ordering.
    fn is_orderable(field: ConversionRequestFilterField) -> bool {
        !matches!(
            field,
            ConversionRequestFilterField::Status
                | ConversionRequestFilterField::TargetMode
                | ConversionRequestFilterField::InitiatorSide,
        )
    }
}

fn reject_ordered(op: FilterOp, field: &str) -> Result<(), String> {
    match op {
        FilterOp::Eq | FilterOp::Ne | FilterOp::In => Ok(()),
        other => Err(format!(
            "operator {other:?} is not supported on `{field}`; use `eq`, `ne`, or `in`"
        )),
    }
}

impl ODataFieldMapping<ConversionRequestFilterField> for ConversionRequestODataMapper {
    type Entity = conversion_requests::Entity;

    fn extract_cursor_value(
        model: &conversion_requests::Model,
        field: ConversionRequestFilterField,
    ) -> sea_orm::Value {
        match field {
            ConversionRequestFilterField::Id => sea_orm::Value::Uuid(Some(model.id)),
            ConversionRequestFilterField::TenantId => sea_orm::Value::Uuid(Some(model.tenant_id)),
            ConversionRequestFilterField::ParentId => sea_orm::Value::Uuid(model.parent_id),
            ConversionRequestFilterField::Status => sea_orm::Value::SmallInt(Some(model.status)),
            ConversionRequestFilterField::TargetMode => {
                sea_orm::Value::SmallInt(Some(model.target_mode))
            }
            ConversionRequestFilterField::InitiatorSide => {
                sea_orm::Value::SmallInt(Some(model.initiator_side))
            }
            ConversionRequestFilterField::RequestedBy => {
                sea_orm::Value::Uuid(Some(model.requested_by))
            }
            ConversionRequestFilterField::CreatedAt => {
                sea_orm::Value::TimeDateTimeWithTimeZone(Some(model.requested_at))
            }
            ConversionRequestFilterField::ExpiresAt => {
                sea_orm::Value::TimeDateTimeWithTimeZone(Some(model.expires_at))
            }
            ConversionRequestFilterField::UpdatedAt => {
                sea_orm::Value::TimeDateTimeWithTimeZone(model.resolved_at)
            }
        }
    }
}

/// Pagination limits for the conversion-request listing surface.
/// Mirrors [`super::metadata::METADATA_LIMIT_CFG`] /
/// [`super::reads::TENANT_LISTING_LIMIT_CFG`] so every AM listing
/// endpoint shares one platform-wide cap. The gear-config
/// `listing.max_top` accessor remains for future REST handlers that
/// want to surface the per-deployment cap; the repo seam itself uses
/// this constant to defend against builders that forget to clamp.
const CONVERSION_LISTING_LIMIT_CFG: LimitCfg = LimitCfg {
    default: 50,
    max: 200,
};

// ---------------------------------------------------------------------------
// Free functions implementing each ConversionRepo method.
// ---------------------------------------------------------------------------

async fn insert_pending(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    new: &NewConversionRequest,
) -> Result<ConversionRequest, DomainError> {
    // `requested_at` is supplied by the caller (the service layer's
    // `now_fn` clock seam — see `NewConversionRequest`), not read from a
    // wall-clock here, so the repo stays deterministic and unit tests
    // can pin the column value exactly.
    let am = conversion_requests::ActiveModel {
        id: ActiveValue::Set(new.id),
        tenant_id: ActiveValue::Set(new.tenant_id),
        parent_id: ActiveValue::Set(new.parent_id),
        child_tenant_name: ActiveValue::Set(new.child_tenant_name.clone()),
        initiator_side: ActiveValue::Set(new.initiator_side.as_smallint()),
        target_mode: ActiveValue::Set(new.target_mode.as_smallint()),
        status: ActiveValue::Set(ConversionStatus::Pending.as_smallint()),
        requested_by: ActiveValue::Set(new.requested_by),
        approved_by: ActiveValue::Set(None),
        cancelled_by: ActiveValue::Set(None),
        rejected_by: ActiveValue::Set(None),
        requested_at: ActiveValue::Set(new.requested_at),
        resolved_at: ActiveValue::Set(None),
        expires_at: ActiveValue::Set(new.expires_at),
        deleted_at: ActiveValue::Set(None),
        requested_comment: ActiveValue::Set(new.requested_comment.clone()),
        approved_comment: ActiveValue::Set(None),
        cancelled_comment: ActiveValue::Set(None),
        rejected_comment: ActiveValue::Set(None),
    };
    let tenant_id = new.tenant_id;
    let scope_owned = scope.clone();
    // The service checked the tenant before building `new`, outside any
    // transaction. Re-check it here, in the same SERIALIZABLE transaction
    // as the INSERT: a soft delete (and an erasure after it) that commits
    // in between would otherwise leave a pending request on a deleted
    // tenant, carrying the name the erasure has already replaced. A soft
    // delete racing this transaction conflicts with it (it writes the
    // tenant row read here and reads the pending rows written here), so
    // one of the two retries and sees the other's outcome.
    let insert_res = with_serializable_retry(&repo.db, move || {
        let scope = scope_owned.clone();
        let am = am.clone();
        Box::new(move |tx: &DbTx<'_>| {
            Box::pin(async move {
                ensure_tenant_active_tx(tx, tenant_id).await?;
                conversion_requests::Entity::insert(am)
                    .secure()
                    // INSERT path: `scope_unchecked` per the entity-level
                    // contract (Scopable INSERT-time clamps are not the
                    // right model — the row is being created and cannot
                    // yet be filtered against the caller's scope).
                    // Authorization for the operation as a whole is
                    // enforced upstream at the service-layer dual-consent
                    // role check on the caller-supplied
                    // `ConversionCaller`. Mirrors the `tenants` INSERT
                    // posture in `repo_impl::lifecycle::insert_provisioning`.
                    .scope_unchecked(&scope)
                    .map_err(map_scope_to_tx)?
                    .exec_with_returning(tx)
                    .await
                    .map_err(|err| match err {
                        // A pending request already exists: routine, so
                        // classified here rather than by the generic DB
                        // classifier, which logs a warning.
                        ScopeError::Db(db_err) if is_unique_violation(&db_err) => {
                            TxError::Domain(DomainError::AlreadyExists {
                                detail: "a pending conversion request exists".to_owned(),
                            })
                        }
                        other => map_scope_to_tx(other),
                    })
            })
        })
    })
    .await;

    match insert_res {
        Ok(model) => entity_to_conversion(model),
        // A unique violation leaves the transaction as `AlreadyExists`;
        // the INSERT is the only write in it.
        Err(DomainError::AlreadyExists { .. }) => {
            // Partial-unique-index violation on
            // `ux_conversion_requests_pending` — re-read the existing
            // pending row to surface [`DomainError::PendingExists`]
            // with the conflicting request id.
            //
            // Today the only non-PK unique on the table is the pending
            // partial-unique; the fall-through `Internal` arm covers a
            // hypothetical PK collision so a contract change is loud.
            let conn = repo.db.conn()?;
            let existing = conversion_requests::Entity::find()
                .secure()
                // Read uses `allow_all` for the same reason the INSERT
                // uses `scope_unchecked`: the entity is declared
                // `no_tenant`/`no_resource`, so narrowing has no
                // resolvable property and would silently mask the
                // conflicting row.
                .scope_with(&AccessScope::allow_all())
                .filter(
                    Condition::all()
                        .add(conversion_requests::Column::TenantId.eq(new.tenant_id))
                        .add(
                            conversion_requests::Column::Status
                                .eq(ConversionStatus::Pending.as_smallint()),
                        )
                        .add(conversion_requests::Column::DeletedAt.is_null()),
                )
                .one(&conn)
                .await
                .map_err(map_scope_err)?;
            match existing {
                Some(row) => Err(DomainError::PendingExists {
                    request_id: row.id.to_string(),
                }),
                None => Err(DomainError::Internal {
                    diagnostic: format!(
                        "insert_pending hit a unique violation on tenant {} but no pending row \
                         was visible on re-read (likely a non-pending unique constraint, e.g. \
                         duplicate request_id PK)",
                        new.tenant_id
                    ),
                    // The driver error itself was logged on `am.db` when
                    // the retry helper classified it.
                    cause: None,
                }),
            }
        }
        Err(other) => Err(other),
    }
}

/// Re-read the tenant a conversion is requested for inside the INSERT's
/// transaction and refuse it unless it is still `Active`, with the same
/// errors as the service's pre-check: missing, `Provisioning` or
/// `Deleted` is `NotFound`, `Suspended` is `Validation`.
async fn ensure_tenant_active_tx(tx: &DbTx<'_>, tenant_id: Uuid) -> Result<(), TxError> {
    let row = tenants::Entity::find()
        .secure()
        // Structural re-read, like the tenant reload in
        // `apply_conversion_approval`: the caller was authorized by the
        // service before the INSERT was built.
        .scope_with(&AccessScope::allow_all())
        .filter(Condition::all().add(tenants::Column::Id.eq(tenant_id)))
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?;
    let not_found = || {
        TxError::Domain(DomainError::NotFound {
            detail: format!("tenant {tenant_id} not found"),
            resource: tenant_id.to_string(),
        })
    };
    let Some(row) = row else {
        return Err(not_found());
    };
    match TenantStatus::from_smallint(row.status) {
        Some(TenantStatus::Active) => Ok(()),
        Some(TenantStatus::Suspended) => Err(TxError::Domain(DomainError::Validation {
            detail: format!(
                "tenant {tenant_id} is not active (status={})",
                TenantStatus::Suspended.as_str()
            ),
        })),
        Some(TenantStatus::Provisioning | TenantStatus::Deleted) => Err(not_found()),
        None => Err(TxError::Domain(DomainError::Internal {
            diagnostic: format!("tenants.status out-of-domain value: {}", row.status),
            cause: None,
        })),
    }
}

async fn find_by_id(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    id: Uuid,
) -> Result<Option<ConversionRequest>, DomainError> {
    let conn = repo.db.conn()?;
    let row = conversion_requests::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(id_eq_alive(id))
        .one(&conn)
        .await
        .map_err(map_scope_err)?;
    match row {
        Some(r) => Ok(Some(entity_to_conversion(r)?)),
        None => Ok(None),
    }
}

async fn find_pending_for_tenant(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
) -> Result<Option<ConversionRequest>, DomainError> {
    // `conversion_requests` declares `tenant_col = "tenant_id"` +
    // `resource_col = "id"`, so a narrowed scope from the caller
    // (e.g. `for_tenant(tenant_id)`) compiles to a real DB-level
    // clamp. The caller is responsible for passing a scope that
    // covers `tenant_id`; here we forward it verbatim so the repo
    // does not paper over a mis-routed caller.
    let conn = repo.db.conn()?;
    let row = conversion_requests::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(
            Condition::all()
                .add(conversion_requests::Column::TenantId.eq(tenant_id))
                .add(
                    conversion_requests::Column::Status.eq(ConversionStatus::Pending.as_smallint()),
                )
                .add(conversion_requests::Column::DeletedAt.is_null()),
        )
        .one(&conn)
        .await
        .map_err(map_scope_err)?;
    match row {
        Some(r) => Ok(Some(entity_to_conversion(r)?)),
        None => Ok(None),
    }
}

/// Shared body for the four guarded `transition_pending_to_*` methods.
///
/// Runs a single `UPDATE … WHERE id = ? AND status = pending AND
/// deleted_at IS NULL` with the caller-supplied column patches. On
/// `rows_affected == 0` re-reads the row to distinguish
/// [`DomainError::NotFound`] from [`DomainError::AlreadyResolved`] per
/// the trait contract; on `rows_affected == 1` re-reads the row to
/// return the post-transition snapshot to the caller.
/// Terminal-resolve (cancel) every still-pending conversion request
/// whose subject tenant is being soft-deleted, INSIDE the caller's
/// transaction. Called by the tenant repo's
/// `schedule_deletion` SERIALIZABLE TX so the tenant flip and the
/// conversion resolution commit or roll back together — a `204` from
/// DELETE `/tenants/{id}` can never leave a `pending` row dangling on
/// a tombstoned tenant. Lives here (not in `updates.rs`) so ownership
/// of the `conversion_requests` guarded-transition shape stays with
/// the conversion repo.
///
/// Only rows keyed by `tenant_id = :id` can exist at this point: a
/// parent with non-deleted children is rejected by the
/// `TenantHasChildren` guard before the TX, so inbound conversions of
/// live children never reach this path.
///
/// `allow_all`: this is a structural cascade inside an
/// already-authorized delete (PDP gate at the service layer), same
/// rationale as the closure rewrite in the same TX. The
/// `status = Pending AND deleted_at IS NULL` fence makes the cascade
/// idempotent — a soft-delete retry finds no pending row and affects
/// zero rows. Returns `rows_affected`.
pub(super) async fn cancel_pending_on_tenant_delete_tx(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    cancelled_by: Uuid,
    resolved_at: OffsetDateTime,
) -> Result<u64, TxError> {
    let res = conversion_requests::Entity::update_many()
        .col_expr(
            conversion_requests::Column::Status,
            Expr::value(ConversionStatus::Cancelled.as_smallint()),
        )
        .col_expr(
            conversion_requests::Column::CancelledBy,
            Expr::value(Some(cancelled_by)),
        )
        .col_expr(
            conversion_requests::Column::ResolvedAt,
            Expr::value(Some(resolved_at)),
        )
        .col_expr(
            conversion_requests::Column::CancelledComment,
            Expr::value(Some("subject tenant deleted".to_owned())),
        )
        .filter(
            Condition::all()
                .add(conversion_requests::Column::TenantId.eq(tenant_id))
                .add(
                    conversion_requests::Column::Status.eq(ConversionStatus::Pending.as_smallint()),
                )
                .add(conversion_requests::Column::DeletedAt.is_null()),
        )
        .secure()
        .scope_with(&AccessScope::allow_all())
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(res.rows_affected)
}

/// Replace the tenant name carried on every conversion request of
/// `tenant_id` with `erased_name`, INSIDE the caller's transaction.
/// Called by the tenant repo's `erase_tenant_name` SERIALIZABLE TX so
/// the tenant row and this copy of its name are erased together: once
/// the child is deleted, the parent-side conversion reads can no longer
/// resolve its live name and fall back to this copy.
///
/// Every row keyed by `tenant_id = :id` is rewritten, whatever its
/// status, including resolved rows the retention job has already
/// soft-deleted: they stay in the table until the tenant's hard delete
/// removes them. Rows where the tenant is the parent
/// (`parent_id = :id`) carry a child's name and are left alone.
///
/// `allow_all`: a structural cascade inside an already-authorized
/// erasure (PDP gate at the service layer), same rationale as
/// [`cancel_pending_on_tenant_delete_tx`]. The
/// `child_tenant_name <> erased_name` fence makes a repeated erasure
/// affect zero rows. Returns `rows_affected`.
pub(super) async fn erase_child_tenant_name_tx(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    erased_name: &str,
) -> Result<u64, TxError> {
    let res = conversion_requests::Entity::update_many()
        .col_expr(
            conversion_requests::Column::ChildTenantName,
            Expr::value(erased_name.to_owned()),
        )
        .filter(
            Condition::all()
                .add(conversion_requests::Column::TenantId.eq(tenant_id))
                .add(conversion_requests::Column::ChildTenantName.ne(erased_name)),
        )
        .secure()
        .scope_with(&AccessScope::allow_all())
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(res.rows_affected)
}

async fn run_guarded_transition<F>(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    request_id: Uuid,
    new_status: ConversionStatus,
    apply_columns: F,
) -> Result<ConversionRequest, DomainError>
where
    F: FnOnce(
        sea_orm::UpdateMany<conversion_requests::Entity>,
    ) -> sea_orm::UpdateMany<conversion_requests::Entity>,
{
    let conn = repo.db.conn()?;
    let mut update = conversion_requests::Entity::update_many().col_expr(
        conversion_requests::Column::Status,
        Expr::value(new_status.as_smallint()),
    );
    update = apply_columns(update);
    let res = update
        .filter(
            Condition::all()
                .add(conversion_requests::Column::Id.eq(request_id))
                .add(
                    conversion_requests::Column::Status.eq(ConversionStatus::Pending.as_smallint()),
                )
                .add(conversion_requests::Column::DeletedAt.is_null()),
        )
        .secure()
        .scope_with(scope)
        .exec(&conn)
        .await
        .map_err(map_scope_err)?;

    if res.rows_affected == 0 {
        // The fence rejected this UPDATE: either the row does not
        // exist (NotFound) or it has already left `pending`
        // (AlreadyResolved). Re-read once to disambiguate; the same
        // tx-less pattern as the tenant repo's PATCH path because
        // the trait contract documents the two outcomes as caller-
        // observable distinct errors.
        let existing = conversion_requests::Entity::find()
            .secure()
            // Re-read with `allow_all` so a narrowed caller scope
            // cannot turn `AlreadyResolved` into a misleading
            // `NotFound`; mirrors the rationale in the
            // unique-violation re-read in `insert_pending`. Permanent posture:
            // the entity is `no_tenant, no_resource` and the read is
            // a diagnostic disambiguation on a row we already touched.
            .scope_with(&AccessScope::allow_all())
            .filter(
                Condition::all()
                    .add(conversion_requests::Column::Id.eq(request_id))
                    .add(conversion_requests::Column::DeletedAt.is_null()),
            )
            .one(&conn)
            .await
            .map_err(map_scope_err)?;
        return match existing {
            Some(_) => Err(DomainError::AlreadyResolved),
            None => Err(DomainError::ConversionRequestNotFound {
                detail: format!("conversion request {request_id} not found"),
                resource: request_id.to_string(),
            }),
        };
    }

    // Re-read the post-transition row to surface the new column
    // values (status, resolved_at, *_by). The fence above guarantees
    // exactly one row was updated, so the `Option::None` branch here
    // is theoretically unreachable; surface it as `Internal` if the
    // row vanished between UPDATE and SELECT (would only happen if
    // the FK ON DELETE CASCADE fired in the gap, e.g. parent tenant
    // hard-deleted concurrently — operator-action territory).
    let fresh = conversion_requests::Entity::find()
        .secure()
        // Post-transition re-read uses `allow_all` so a narrowed
        // caller scope cannot mask a row we just successfully
        // updated. Same posture as the unique-violation re-read above.
        .scope_with(&AccessScope::allow_all())
        .filter(id_eq_alive(request_id))
        .one(&conn)
        .await
        .map_err(map_scope_err)?
        .ok_or_else(|| DomainError::Internal {
            diagnostic: format!(
                "conversion request {request_id} disappeared after successful transition \
                 (likely a concurrent FK cascade from tenant hard-delete)"
            ),
            cause: None,
        })?;
    entity_to_conversion(fresh)
}

async fn __transition_pending_to_approved_test_only(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    request_id: Uuid,
    approved_by: Uuid,
    resolved_at: OffsetDateTime,
    comment: Option<String>,
) -> Result<ConversionRequest, DomainError> {
    run_guarded_transition(
        repo,
        scope,
        request_id,
        ConversionStatus::Approved,
        move |q| {
            q.col_expr(
                conversion_requests::Column::ApprovedBy,
                Expr::value(Some(approved_by)),
            )
            .col_expr(
                conversion_requests::Column::ResolvedAt,
                Expr::value(Some(resolved_at)),
            )
            .col_expr(
                conversion_requests::Column::ApprovedComment,
                Expr::value(comment),
            )
        },
    )
    .await
}

async fn transition_pending_to_cancelled(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    request_id: Uuid,
    cancelled_by: Uuid,
    resolved_at: OffsetDateTime,
    comment: Option<String>,
) -> Result<ConversionRequest, DomainError> {
    run_guarded_transition(
        repo,
        scope,
        request_id,
        ConversionStatus::Cancelled,
        move |q| {
            q.col_expr(
                conversion_requests::Column::CancelledBy,
                Expr::value(Some(cancelled_by)),
            )
            .col_expr(
                conversion_requests::Column::ResolvedAt,
                Expr::value(Some(resolved_at)),
            )
            .col_expr(
                conversion_requests::Column::CancelledComment,
                Expr::value(comment),
            )
        },
    )
    .await
}

async fn transition_pending_to_rejected(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    request_id: Uuid,
    rejected_by: Uuid,
    resolved_at: OffsetDateTime,
    comment: Option<String>,
) -> Result<ConversionRequest, DomainError> {
    run_guarded_transition(
        repo,
        scope,
        request_id,
        ConversionStatus::Rejected,
        move |q| {
            q.col_expr(
                conversion_requests::Column::RejectedBy,
                Expr::value(Some(rejected_by)),
            )
            .col_expr(
                conversion_requests::Column::ResolvedAt,
                Expr::value(Some(resolved_at)),
            )
            .col_expr(
                conversion_requests::Column::RejectedComment,
                Expr::value(comment),
            )
        },
    )
    .await
}

async fn transition_pending_to_expired(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    request_id: Uuid,
    resolved_at: OffsetDateTime,
) -> Result<ConversionRequest, DomainError> {
    run_guarded_transition(
        repo,
        scope,
        request_id,
        ConversionStatus::Expired,
        move |q| {
            q.col_expr(
                conversion_requests::Column::ResolvedAt,
                Expr::value(Some(resolved_at)),
            )
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// Apply-conversion-approval — single-TX dual-consent apply.
// ---------------------------------------------------------------------------

/// Atomic dual-consent apply driver. Owns the ONE transaction that
/// re-loads the pending row, the converting tenant, and the parent
/// tenant; runs the GTS type re-evaluation BEFORE flipping any tenant
/// flag; flips `tenants.self_managed`; rewrites the barrier on every
/// affected `tenant_closure` row; and stamps the request transition
/// to `Approved`. Wrapped by [`with_serializable_retry`] so the entire
/// recompute survives `40001` contention without leaking partial
/// state.
// @cpt-begin:cpt-cf-account-management-algo-managed-self-managed-modes-dual-consent-apply:p1:inst-algo-dual-consent-apply-impl
// @cpt-begin:cpt-cf-account-management-dod-managed-self-managed-modes-dual-consent-apply:p1:inst-dod-dual-consent-apply-impl
// @cpt-begin:cpt-cf-account-management-dod-managed-self-managed-modes-barrier-rematerialization-consistency:p1:inst-dod-barrier-rematerialization
// @cpt-begin:cpt-cf-account-management-dod-managed-self-managed-modes-mixed-mode-tree-consistency:p1:inst-dod-mixed-mode-tree-consistency-impl
#[allow(
    clippy::too_many_lines,
    reason = "single-TX dual-consent apply is the load-bearing seam; splitting it would obscure the strict step ordering (re-load -> type re-eval -> flip -> closure rewrite -> request stamp) the apply algorithm pins"
)]
async fn apply_conversion_approval(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    input: ApplyConversionApprovalInput,
) -> Result<ConversionRequest, DomainError> {
    // Service-trust boundary: the repo intentionally does NOT
    // cross-check `approver_uuid` against an actor registry (see
    // the TODO on `ApplyConversionApprovalInput::approver_uuid`).
    // We still fail closed on `Uuid::nil()` — the most common
    // service-layer bug (default-constructed actor) — so a buggy
    // handler cannot persist a nil-actor approval and corrupt the
    // audit trail. A `debug_assert!` would disappear in release
    // builds; a domain error returned before the retry loop is
    // the production-correct guard.
    // Tracking: gears-rust#1813-followup.
    if input.approver_uuid.is_nil() {
        return Err(DomainError::internal(
            "apply_conversion_approval: approver_uuid MUST NOT be Uuid::nil() (service-layer bug)",
        ));
    }
    let scope_owned = scope.clone();
    with_serializable_retry(&repo.db, move || {
        // `with_serializable_retry` invokes this factory once per
        // attempt (up to `MAX_SERIALIZABLE_ATTEMPTS`). Clone the
        // owned values per attempt so the inner FnOnce can consume
        // them by `move`. `input` is owned by-value (not Copy since
        // the audit-comment field is `Option<String>`); cloning is
        // cheap because the struct is value-typed.
        let scope = scope_owned.clone();
        let input = input.clone();
        Box::new(move |tx: &DbTx<'_>| {
            Box::pin(async move {
                // 1. Re-load the pending row inside the TX. SI / SSI
                //    anti-dependency anchor — peer writes that flip
                //    the row out from under us surface as `40001`.
                let req_row = conversion_requests::Entity::find()
                    .secure()
                    .scope_with(&scope)
                    .filter(
                        Condition::all()
                            .add(conversion_requests::Column::Id.eq(input.request_id))
                            .add(conversion_requests::Column::DeletedAt.is_null()),
                    )
                    .one(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .ok_or_else(|| {
                        TxError::Domain(DomainError::ConversionRequestNotFound {
                            detail: format!("conversion request {} not found", input.request_id),
                            resource: input.request_id.to_string(),
                        })
                    })?;
                if req_row.status != ConversionStatus::Pending.as_smallint() {
                    return Err(TxError::Domain(DomainError::AlreadyResolved));
                }

                // Cross-check the caller-supplied `input` against the
                // freshly-reloaded request row. The trait doc on
                // `apply_conversion_approval` documents the input as
                // narrowing-only and not trusted; this is the
                // load-bearing fence that enforces the contract.
                // Mismatched `target_tenant_id` would have us flip
                // `self_managed` and rewrite the closure barrier on
                // the WRONG tenant, while only stamping the request
                // transition. Mismatched `target_mode` would persist
                // a `tenants.self_managed` value the request did not
                // request. Either is a caller bug (today the service
                // path passes matching values), surface as
                // `Internal` so the bug is loud.
                if req_row.tenant_id != input.target_tenant_id {
                    return Err(TxError::Domain(DomainError::Internal {
                        diagnostic: format!(
                            "apply_conversion_approval: input.target_tenant_id ({}) \
                             does not match the reloaded request row's tenant_id ({}); \
                             caller MUST pass values matching the row",
                            input.target_tenant_id, req_row.tenant_id
                        ),
                        cause: None,
                    }));
                }
                if req_row.target_mode != input.target_mode.as_smallint() {
                    return Err(TxError::Domain(DomainError::Internal {
                        diagnostic: format!(
                            "apply_conversion_approval: input.target_mode ({}) does not \
                             match the reloaded request row's target_mode ({}); caller \
                             MUST pass values matching the row",
                            input.target_mode.as_smallint(),
                            req_row.target_mode
                        ),
                        cause: None,
                    }));
                }

                let parent_id_from_req = req_row.parent_id.ok_or_else(|| {
                    TxError::Domain(DomainError::Internal {
                        diagnostic: format!(
                            "conversion {}: parent_id missing on pending row; root-tenant guard \
                             should have rejected this earlier",
                            input.request_id
                        ),
                        cause: None,
                    })
                })?;

                // 2. Re-load the converting tenant + status precondition.
                //
                // No `deleted_at IS NULL` filter here: a tenant that
                // was `Active` at the service-level precheck and got
                // soft-deleted before this TX opens still has a row
                // (with `status = Deleted` and `deleted_at` set), and
                // the documented contract says the failure surfaces
                // as `Validation` (inactive tenant), NOT `NotFound`.
                // The status check below catches that case. The only
                // path where this reload returns `None` is when the
                // tenant was hard-deleted between request and approve
                // — the FK cascade would have wiped the conversion
                // row too, so we wouldn't have reached this point.
                //
                // `allow_all` (not the forwarded `scope`) is load-
                // bearing here: the forwarded `scope` is the
                // conversion-row clamp built by
                // [`ConversionService::conversion_repo_scope`] —
                // shaped for the `conversion_requests` entity
                // (`OWNER_TENANT_ID` on `tenant_id`). `tenants`
                // declares `resource_col = "id"` only, so an
                // `OWNER_TENANT_ID`-shaped filter does not resolve on
                // `tenants` and the secure-extension would fail-
                // closed — silently turning the load into a
                // `WHERE false` and surfacing `NotFound` on a row that
                // exists. The service-layer caller-visibility fence on
                // the parent ([`require_caller_tenant_visible`]) has
                // already authorized the caller's identity; the
                // converting child for a parent-side approval may sit
                // behind the closure barrier and be invisible to a
                // parent-narrowed `tenants` scope anyway, so the
                // structural reload uses `allow_all` to mirror the
                // parent-row reload below.
                let tenant_row = tenants::Entity::find()
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .filter(Condition::all().add(tenants::Column::Id.eq(input.target_tenant_id)))
                    .one(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .ok_or_else(|| {
                        TxError::Domain(DomainError::NotFound {
                            detail: format!("tenant {} not found", input.target_tenant_id),
                            resource: input.target_tenant_id.to_string(),
                        })
                    })?;
                if tenant_row.status != TenantStatus::Active.as_smallint() {
                    // Decode the raw SMALLINT into the canonical
                    // lowercase token (`provisioning` / `suspended` /
                    // `deleted` / ...) so a tenant that flips inactive
                    // between the service precheck and the TX recheck
                    // surfaces with the same string the rest of the
                    // service's validation errors use, instead of the
                    // engine-internal `status=2`. Any unrecognised
                    // value (which would indicate a corrupt row, not a
                    // race) falls back to the raw integer for triage.
                    let observed = TenantStatus::from_smallint(tenant_row.status)
                        .map_or_else(|| tenant_row.status.to_string(), |s| s.as_str().to_owned());
                    return Err(TxError::Domain(DomainError::Validation {
                        detail: format!(
                            "tenant {} is not active (status={observed})",
                            tenant_row.id,
                        ),
                    }));
                }
                // TOCTOU guard for the service-layer type compatibility
                // check. `ConversionService::approve` runs the
                // `allowed_parent_types` barrier on the snapshot of
                // both tenants it loads outside this TX; the values it
                // observed flow in via
                // `expected_tenant_type_uuid` / `expected_parent_tenant_type_uuid`.
                // A peer that retyped this tenant between the service's
                // check and the TX would otherwise leave us approving
                // against a stale pairing. Mismatched type surfaces as
                // `Validation` so the conversion request stays
                // recoverable — operator retries approve, the service
                // re-runs the check on fresh rows. The `self_managed`
                // flip below also pins `tenant_type_uuid = expected` as
                // defence-in-depth.
                if tenant_row.tenant_type_uuid != input.expected_tenant_type_uuid {
                    return Err(TxError::Domain(DomainError::Validation {
                        detail: format!(
                            "tenant {} type changed under TX (expected {}, observed {}); \
                             retry approve so the service re-runs the type compatibility check",
                            tenant_row.id,
                            input.expected_tenant_type_uuid,
                            tenant_row.tenant_type_uuid,
                        ),
                    }));
                }

                // 3. Re-load the parent tenant for the parent-side
                //    status precondition + the parent-side TOCTOU
                //    guard on `tenant_type_uuid`.
                //
                // No `deleted_at IS NULL` filter on the load: a peer
                // soft-delete of the parent between request and
                // approve leaves the row in place with `deleted_at`
                // set, and the failure is recoverable user-state
                // (operator un-deletes / caller retries after the
                // parent is reactivated), NOT a system fault. The
                // service-layer `approve` prechecks the parent for
                // `Active` before reaching this TX, so this branch
                // is defence-in-depth — but the disambiguation
                // matters: a hard-delete is structurally impossible
                // here (the FK cascade on `conversion_requests.parent_id`
                // would have removed this request row first), so a
                // truly missing row is the only `Internal` path; a
                // soft-deleted or suspended parent surfaces as
                // `Validation` to mirror the converting-tenant
                // status-flip arm earlier in this transaction.
                let parent_row = tenants::Entity::find()
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .filter(Condition::all().add(tenants::Column::Id.eq(parent_id_from_req)))
                    .one(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .ok_or_else(|| {
                        TxError::Domain(DomainError::Internal {
                            diagnostic: format!(
                                "conversion {}: parent tenant {parent_id_from_req} hard-deleted \
                                 between request and approve (FK cascade should have removed this \
                                 request row first)",
                                input.request_id
                            ),
                            cause: None,
                        })
                    })?;
                if parent_row.status != TenantStatus::Active.as_smallint() {
                    let observed = TenantStatus::from_smallint(parent_row.status)
                        .map_or_else(|| parent_row.status.to_string(), |s| s.as_str().to_owned());
                    return Err(TxError::Domain(DomainError::Validation {
                        detail: format!(
                            "parent tenant {} is not active (status={observed})",
                            parent_row.id,
                        ),
                    }));
                }
                // TOCTOU guard mirroring the converting-tenant arm
                // above. Type-compatibility was evaluated by the
                // service on the parent snapshot it loaded outside
                // this TX; a peer retype since then forces the
                // service to re-run the check on fresh rows.
                if parent_row.tenant_type_uuid != input.expected_parent_tenant_type_uuid {
                    return Err(TxError::Domain(DomainError::Validation {
                        detail: format!(
                            "parent tenant {} type changed under TX (expected {}, observed {}); \
                             retry approve so the service re-runs the type compatibility check",
                            parent_row.id,
                            input.expected_parent_tenant_type_uuid,
                            parent_row.tenant_type_uuid,
                        ),
                    }));
                }

                // 4. Flip `tenants.self_managed`.
                //
                // The UPDATE filter pins the tenant id, `status =
                // Active`, AND `tenant_type_uuid = expected` so a peer
                // that committed a suspend / soft-delete OR a retype
                // between the step-2 precheck and this point cannot
                // have its tenant silently flipped under us. The
                // explicit reload + checks above already cover both
                // races; the WHERE-clause predicate is defence-in-
                // depth against a future caller that bypasses the
                // reload. On `rows_affected == 0` we surface
                // `Validation` (status / type changed under our feet)
                // — the caller's apply rolls back, the pending row
                // remains for a retry once the operator reconciles
                // the tenant. `updated_at` is stamped from the service-
                // supplied `resolved_at` so the column write is
                // deterministic alongside the request transition.
                let new_self_managed = matches!(input.target_mode, TargetMode::SelfManaged);
                let flip_res = tenants::Entity::update_many()
                    .col_expr(tenants::Column::SelfManaged, Expr::value(new_self_managed))
                    .col_expr(tenants::Column::UpdatedAt, Expr::value(input.resolved_at))
                    .filter(
                        Condition::all()
                            .add(tenants::Column::Id.eq(input.target_tenant_id))
                            .add(tenants::Column::Status.eq(TenantStatus::Active.as_smallint()))
                            .add(
                                tenants::Column::TenantTypeUuid.eq(input.expected_tenant_type_uuid),
                            )
                            .add(tenants::Column::DeletedAt.is_null()),
                    )
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                if flip_res.rows_affected == 0 {
                    return Err(TxError::Domain(DomainError::Validation {
                        detail: format!(
                            "tenant {} flip predicate did not match under TX (status or \
                             tenant_type_uuid changed between precheck and flip); retry approve",
                            input.target_tenant_id
                        ),
                    }));
                }

                // 5. Recompute closure-row barriers for every row
                //    whose strict (ancestor, descendant] path crosses
                //    the converted tenant. The strategy snapshots
                //    the relevant `(id, parent_id, self_managed)`
                //    triples in-Rust and walks each affected closure
                //    row's strict path against the post-flip values
                //    so the recompute is engine-agnostic. Any closure
                //    row whose path does NOT cross the converted
                //    tenant retains its existing barrier.
                //
                // No `deleted_at IS NULL` filter on the snapshot:
                // `tenant_closure` rows are retained for soft-deleted
                // descendants until the FK CASCADE fires on hard-
                // delete, so the barrier MUST be recomputed for those
                // rows too. Excluding soft-deleted tenants from
                // `parent_map` would cause `strict_path_crosses_impl`
                // to fail to walk through them, silently leaving
                // stale barrier values until retention cleanup — the
                // integrity checker would then flag the divergence.
                //
                // NOTE(ordering): this snapshot MUST run after the
                // step-4 `tenants.self_managed` flip above —
                // `recompute_barriers_for_subtree` consumes
                // `self_managed_map` for the converted tenant and
                // expects the POST-flip value. A future refactor that
                // hoists this read above the flip silently feeds
                // stale data into the barrier rewrite (no test pins
                // the order today; the integrity checker would only
                // flag the divergence after the fact).
                //
                // We bound the snapshot to exactly the tenants whose
                // `(parent_id, self_managed)` may appear on a
                // `strict_path` walk: `strict_path_crosses_impl` walks
                // `descendant_id` UP via `parent_map` until it
                // reaches `ancestor_id`. For every closure row in the
                // `candidate_rows` set below, both endpoints belong
                // to `ancestors(target) ∪ subtree(target)` (the union
                // of the upward chain to root and the entire downward
                // subtree); every node walked between the endpoints
                // is also in that union by transitivity. Loading the
                // full `tenants` table would still be correct but is
                // O(N) per retry attempt — the bounded load is
                // O(depth + subtree_size). Both subqueries hit
                // `tenant_closure` (indexed) and never the full
                // `tenants` table.
                let descendants_of_target: Vec<Uuid> = tenant_closure::Entity::find()
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .filter(
                        Condition::all()
                            .add(tenant_closure::Column::AncestorId.eq(input.target_tenant_id)),
                    )
                    .all(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .into_iter()
                    .map(|r| r.descendant_id)
                    .collect();
                let ancestors_of_target: Vec<Uuid> = tenant_closure::Entity::find()
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .filter(
                        Condition::all()
                            .add(tenant_closure::Column::DescendantId.eq(input.target_tenant_id)),
                    )
                    .all(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .into_iter()
                    .map(|r| r.ancestor_id)
                    .collect();

                // Chunked `IN()` load over the bounded id set —
                // mirrors the `candidate_rows` chunking further down
                // to stay under the PG 65535-param ceiling. Wrapped
                // in its own block so the `const` can sit at the top
                // of the scope (satisfies
                // `clippy::items-after-statements`).
                let tenant_snapshots: Vec<(Uuid, Option<Uuid>, bool)> = {
                    const TENANT_LOAD_IN_CHUNK: usize = 4_096;

                    // Union ancestors + descendants. Closure self-rows
                    // make the target appear in both lists; `dedup`
                    // collapses the duplicate.
                    let mut relevant_ids: Vec<Uuid> =
                        Vec::with_capacity(ancestors_of_target.len() + descendants_of_target.len());
                    relevant_ids.extend(&ancestors_of_target);
                    relevant_ids.extend(&descendants_of_target);
                    relevant_ids.sort_unstable();
                    relevant_ids.dedup();

                    let mut snapshots: Vec<(Uuid, Option<Uuid>, bool)> =
                        Vec::with_capacity(relevant_ids.len());
                    for chunk in relevant_ids.chunks(TENANT_LOAD_IN_CHUNK) {
                        let rows = tenants::Entity::find()
                            .secure()
                            .scope_with(&AccessScope::allow_all())
                            .filter(
                                Condition::all()
                                    .add(tenants::Column::Id.is_in(chunk.iter().copied())),
                            )
                            .all(tx)
                            .await
                            .map_err(map_scope_to_tx)?;
                        snapshots.extend(
                            rows.into_iter()
                                .map(|t| (t.id, t.parent_id, t.self_managed)),
                        );
                    }
                    snapshots
                };
                let parent_map: HashMap<Uuid, Option<Uuid>> = tenant_snapshots
                    .iter()
                    .map(|(id, p, _)| (*id, *p))
                    .collect();
                let self_managed_map: HashMap<Uuid, bool> = tenant_snapshots
                    .iter()
                    .map(|(id, _, sm)| (*id, *sm))
                    .collect();

                // Affected rows: every closure row whose strict path
                // crosses the converted tenant. Pull every row in the
                // converted tenant's descendant set (via the
                // `descendants_of_target` list already computed
                // above). For each such row, recompute the barrier —
                // the path crosses the target iff `ancestor_id` is a
                // strict ancestor of (or equal to) the target's
                // parent.

                if !descendants_of_target.is_empty() {
                    // Chunked `IN()` over `descendants_of_target` —
                    // 4096 leaves headroom for the PG 65535 param
                    // ceiling. Replace with self-join on
                    // `tenant_closure` once the recursive-CTE work
                    // lands.
                    const CLOSURE_DESCENDANTS_IN_CHUNK: usize = 4_096;
                    let mut candidate_rows: Vec<tenant_closure::Model> = Vec::new();
                    for chunk in descendants_of_target.chunks(CLOSURE_DESCENDANTS_IN_CHUNK) {
                        let chunk_rows = tenant_closure::Entity::find()
                            .secure()
                            .scope_with(&AccessScope::allow_all())
                            .filter(Condition::all().add(
                                tenant_closure::Column::DescendantId.is_in(chunk.iter().copied()),
                            ))
                            .all(tx)
                            .await
                            .map_err(map_scope_to_tx)?;
                        candidate_rows.extend(chunk_rows);
                    }
                    for row in candidate_rows {
                        if row.ancestor_id == row.descendant_id {
                            continue; // self-row keeps barrier 0
                        }
                        if !strict_path_crosses_impl(
                            &parent_map,
                            row.ancestor_id,
                            row.descendant_id,
                            input.target_tenant_id,
                        ) {
                            continue;
                        }
                        let new_barrier = i16::from(strict_path_has_self_managed_impl(
                            &parent_map,
                            &self_managed_map,
                            row.ancestor_id,
                            row.descendant_id,
                        ));
                        if new_barrier == row.barrier {
                            continue;
                        }
                        tenant_closure::Entity::update_many()
                            .col_expr(tenant_closure::Column::Barrier, Expr::value(new_barrier))
                            .filter(
                                Condition::all()
                                    .add(tenant_closure::Column::AncestorId.eq(row.ancestor_id))
                                    .add(
                                        tenant_closure::Column::DescendantId.eq(row.descendant_id),
                                    ),
                            )
                            .secure()
                            .scope_with(&AccessScope::allow_all())
                            .exec(tx)
                            .await
                            .map_err(map_scope_to_tx)?;
                    }
                }

                // 6. Stamp the request transition LAST so any earlier
                //    failure rolls back via the surrounding TX.
                //
                // The fence repeats `status = Pending AND deleted_at IS
                // NULL` even though step 1 already re-loaded the row in
                // the same TX: on PG, `with_serializable_retry` catches
                // a peer apply via `40001` SERIALIZABLE failure; on
                // SQLite there is no SERIALIZABLE level, so this fence
                // is the only signal that a peer apply landed first
                // and surfaces it as `AlreadyResolved` instead of a
                // silent zero-rows path. Mirrors the
                // `run_guarded_transition` rows-affected disambiguation.
                let stamp_res = conversion_requests::Entity::update_many()
                    .col_expr(
                        conversion_requests::Column::Status,
                        Expr::value(ConversionStatus::Approved.as_smallint()),
                    )
                    .col_expr(
                        conversion_requests::Column::ApprovedBy,
                        Expr::value(Some(input.approver_uuid)),
                    )
                    .col_expr(
                        conversion_requests::Column::ResolvedAt,
                        Expr::value(Some(input.resolved_at)),
                    )
                    .col_expr(
                        conversion_requests::Column::ApprovedComment,
                        Expr::value(input.approval_comment.clone()),
                    )
                    .filter(
                        Condition::all()
                            .add(conversion_requests::Column::Id.eq(input.request_id))
                            .add(
                                conversion_requests::Column::Status
                                    .eq(ConversionStatus::Pending.as_smallint()),
                            )
                            .add(conversion_requests::Column::DeletedAt.is_null()),
                    )
                    .secure()
                    .scope_with(&scope)
                    .exec(tx)
                    .await
                    .map_err(map_scope_to_tx)?;
                if stamp_res.rows_affected == 0 {
                    return Err(TxError::Domain(DomainError::AlreadyResolved));
                }

                let fresh = conversion_requests::Entity::find()
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .filter(id_eq_alive(input.request_id))
                    .one(tx)
                    .await
                    .map_err(map_scope_to_tx)?
                    .ok_or_else(|| {
                        TxError::Domain(DomainError::Internal {
                            diagnostic: format!(
                                "conversion {} disappeared after successful apply",
                                input.request_id
                            ),
                            cause: None,
                        })
                    })?;
                entity_to_conversion(fresh).map_err(TxError::Domain)
            })
        })
    })
    .await
}
// @cpt-end:cpt-cf-account-management-dod-managed-self-managed-modes-mixed-mode-tree-consistency:p1:inst-dod-mixed-mode-tree-consistency-impl
// @cpt-end:cpt-cf-account-management-dod-managed-self-managed-modes-barrier-rematerialization-consistency:p1:inst-dod-barrier-rematerialization
// @cpt-end:cpt-cf-account-management-dod-managed-self-managed-modes-dual-consent-apply:p1:inst-dod-dual-consent-apply-impl
// @cpt-end:cpt-cf-account-management-algo-managed-self-managed-modes-dual-consent-apply:p1:inst-algo-dual-consent-apply-impl

/// Walk the strict `(ancestor, descendant]` path in the parent map and
/// return `true` iff the `target` tenant appears on it.
///
/// Cycle-safe via `parent_map.len()` as the hop cap. A non-cyclic
/// walk through a parent map of size N visits each node at most
/// once: `while let Some(_)` rejects the `None` returned by
/// `parent_map.get(root)` BEFORE entering the body, so the body
/// runs at most N times for a legitimate path. The guard
/// `hops > cap` is checked at the start of each iteration BEFORE
/// the increment; it can only fire after the body has already
/// executed at least N+1 times — a state only reachable when a
/// cycle has caused the loop to re-enter a previously-visited
/// node, at which point we have already iterated past the
/// snapshot size. The one-hop slack between "snapshot size" and
/// "guard fires" is intentional — a non-strict `hops == cap`
/// form would short-circuit a path of exactly length N before
/// its final node could match. Sizing the cap to the snapshot
/// makes the walk correct for any depth representable in the map,
/// while preserving the cycle-safety guarantee. Emits a `warn!`
/// on `am.domain` when the cap fires so the data-integrity event
/// is observable instead of being silently swallowed.
fn strict_path_crosses_impl(
    parent_map: &HashMap<Uuid, Option<Uuid>>,
    ancestor: Uuid,
    descendant: Uuid,
    target: Uuid,
) -> bool {
    let cap = parent_map.len();
    let mut current = Some(descendant);
    let mut hops = 0_usize;
    while let Some(node) = current {
        if hops > cap {
            tracing::warn!(
                target: "am.domain",
                ancestor = %ancestor,
                descendant = %descendant,
                cap,
                "strict_path_crosses_impl: hop cap exceeded (cycle or duplicate edge in parent map); \
                 returning false to stay cycle-safe"
            );
            return false;
        }
        if node == ancestor {
            return false;
        }
        if node == target {
            return true;
        }
        current = parent_map.get(&node).copied().flatten();
        hops += 1;
    }
    false
}

/// Walk the strict `(ancestor, descendant]` path and return `true` iff
/// any tenant on it has `self_managed = true` in the snapshot.
///
/// Hop cap follows the same `parent_map.len()` rule as
/// [`strict_path_crosses_impl`]; see that function's docs for the
/// rationale and observability contract on cycle detection.
fn strict_path_has_self_managed_impl(
    parent_map: &HashMap<Uuid, Option<Uuid>>,
    self_managed_map: &HashMap<Uuid, bool>,
    ancestor: Uuid,
    descendant: Uuid,
) -> bool {
    let cap = parent_map.len();
    let mut current = Some(descendant);
    let mut hops = 0_usize;
    while let Some(node) = current {
        if hops > cap {
            tracing::warn!(
                target: "am.domain",
                ancestor = %ancestor,
                descendant = %descendant,
                cap,
                "strict_path_has_self_managed_impl: hop cap exceeded (cycle or duplicate edge \
                 in parent map); returning false to stay cycle-safe"
            );
            return false;
        }
        if node == ancestor {
            return false;
        }
        if self_managed_map.get(&node).copied().unwrap_or(false) {
            return true;
        }
        current = parent_map.get(&node).copied().flatten();
        hops += 1;
    }
    false
}

async fn list_own_for_tenant(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
    query: &ODataQuery,
) -> Result<Page<ConversionRequest>, DomainError> {
    list_paged(
        repo,
        scope,
        Condition::all().add(conversion_requests::Column::TenantId.eq(tenant_id)),
        query,
    )
    .await
}

async fn list_inbound_for_parent(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    parent_id: Uuid,
    query: &ODataQuery,
) -> Result<Page<ConversionRequest>, DomainError> {
    list_paged(
        repo,
        scope,
        Condition::all().add(conversion_requests::Column::ParentId.eq(parent_id)),
        query,
    )
    .await
}

/// Shared listing body. Applies the caller-supplied base filter (the
/// URL-bound `tenant_id` / `parent_id` pin) and the always-on
/// `deleted_at IS NULL` predicate, then defers `$filter` / `$orderby` /
/// cursor / `$top` / `$skip` handling to `paginate_odata_try` (fallible
/// because `entity_to_conversion` validates the `SMALLINT`-encoded
/// enums and may surface drift as `Internal`).
///
/// Chronological default: when the caller supplies no `$orderby`, we
/// inject `requested_at DESC` into `query.order` so recent rows surface
/// first; `id ASC` is appended by `paginate_odata`'s
/// `ensure_tiebreaker` as the UNIQUE tiebreaker, yielding effective
/// order `(requested_at DESC, id ASC)`. The cursor-key-count check
/// inside `paginate_odata` would reject any pre-OData cursor (none yet
/// emitted on a feature branch).
async fn list_paged(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    base: Condition,
    query: &ODataQuery,
) -> Result<Page<ConversionRequest>, DomainError> {
    let conn = repo.db.conn()?;
    let base = conversion_requests::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(base.add(conversion_requests::Column::DeletedAt.is_null()));

    let query = if query.cursor.is_none() && query.order.is_empty() {
        let mut adjusted = query.clone();
        adjusted.order = adjusted
            .order
            .ensure_tiebreaker("created_at", SortDir::Desc);
        std::borrow::Cow::Owned(adjusted)
    } else {
        std::borrow::Cow::Borrowed(query)
    };
    let page = paginate_odata_try::<
        ConversionRequestFilterField,
        ConversionRequestODataMapper,
        _,
        _,
        _,
        _,
        _,
    >(
        base,
        &conn,
        query.as_ref(),
        ("id", SortDir::Asc),
        CONVERSION_LISTING_LIMIT_CFG,
        entity_to_conversion,
    )
    .await
    .map_err(|e| match e {
        PaginateOdataTryError::OData(odata_err) => DomainError::Validation {
            detail: format!("conversion listing query rejected: {odata_err}"),
        },
        // Caller's domain error is preserved verbatim — an out-of-domain
        // `SMALLINT` value on a `conversion_requests` row surfaces as
        // `Internal` (HTTP 500) per the `entity_to_conversion`
        // classifier, with the bad row identifier in the diagnostic.
        PaginateOdataTryError::MapError(domain_err) => domain_err,
    })?;

    Ok(page)
}

async fn get_own_for_tenant(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    tenant_id: Uuid,
    request_id: Uuid,
) -> Result<Option<ConversionRequest>, DomainError> {
    get_by(
        repo,
        scope,
        request_id,
        Condition::all().add(conversion_requests::Column::TenantId.eq(tenant_id)),
    )
    .await
}

async fn get_inbound_for_parent(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    parent_id: Uuid,
    request_id: Uuid,
) -> Result<Option<ConversionRequest>, DomainError> {
    get_by(
        repo,
        scope,
        request_id,
        Condition::all().add(conversion_requests::Column::ParentId.eq(parent_id)),
    )
    .await
}

/// Shared point-read helper for [`get_own_for_tenant`] /
/// [`get_inbound_for_parent`]. Applies the caller-supplied base
/// predicate (the URL-bound `tenant_id` / `parent_id` pin), the
/// always-on `deleted_at IS NULL` filter, and the secure-extension
/// scope clamp.
///
/// Every miss collapses through `Ok(None)` — including "row exists
/// but is outside scope" — so the service layer can surface every
/// not-found / scope-mismatch through the same `NotFound` channel
/// without an existence-leak distinguisher.
async fn get_by(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    request_id: Uuid,
    base: Condition,
) -> Result<Option<ConversionRequest>, DomainError> {
    let conn = repo.db.conn()?;
    let row = conversion_requests::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(
            base.add(conversion_requests::Column::Id.eq(request_id))
                .add(conversion_requests::Column::DeletedAt.is_null()),
        )
        .one(&conn)
        .await
        .map_err(map_scope_err)?;
    match row {
        Some(r) => Ok(Some(entity_to_conversion(r)?)),
        None => Ok(None),
    }
}

async fn query_expired(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    cutoff: OffsetDateTime,
    batch_size: u32,
) -> Result<Vec<ConversionRequest>, DomainError> {
    let conn = repo.db.conn()?;
    let rows = conversion_requests::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(
            Condition::all()
                .add(
                    conversion_requests::Column::Status.eq(ConversionStatus::Pending.as_smallint()),
                )
                // Inclusive `<=` mirrors the trait contract documented
                // on `ConversionRepo::query_expired` (`expires_at <=
                // cutoff`) and the fake's predicate in
                // `test_support/repo.rs` — a request whose `expires_at`
                // equals the cutoff instant has reached the deadline
                // and SHOULD be expired this tick. The asymmetry vs.
                // the retention sweep below (which uses strict `<` on
                // `resolved_at`) is intentional: retention spares rows
                // resolved at exactly the cutoff for one extra tick so
                // an audit reader observing the listing at the cutoff
                // boundary sees them, while expiry runs at the
                // deadline because the FEATURE doc binds the lifecycle
                // to "now() >= expires_at".
                .add(conversion_requests::Column::ExpiresAt.lte(cutoff))
                .add(conversion_requests::Column::DeletedAt.is_null()),
        )
        .order_by(conversion_requests::Column::ExpiresAt, Order::Asc)
        .order_by(conversion_requests::Column::Id, Order::Asc)
        .limit(u64::from(batch_size))
        .all(&conn)
        .await
        .map_err(map_scope_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(entity_to_conversion(r)?);
    }
    Ok(out)
}

async fn soft_delete_resolved_older_than(
    repo: &ConversionRepoImpl,
    scope: &AccessScope,
    cutoff: OffsetDateTime,
    now: OffsetDateTime,
    batch_size: u32,
) -> Result<u64, DomainError> {
    let conn = repo.db.conn()?;
    // Bound the per-call write set with a SELECT-by-cutoff so the
    // driving cap (`batch_size`) is honoured even on engines whose
    // `UPDATE … LIMIT` support is unreliable across SeaORM dialect
    // back-ends. The two-statement pattern matches the retention-
    // pipeline scan/claim shape used in `repo_impl::retention`.
    let candidate_ids: Vec<Uuid> = conversion_requests::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(
            Condition::all()
                // Resolved rows only: the four non-`Pending` variants.
                // Expressed as `status != Pending` to keep the impl
                // resilient if a future status variant is added.
                .add(
                    conversion_requests::Column::Status.ne(ConversionStatus::Pending.as_smallint()),
                )
                .add(conversion_requests::Column::ResolvedAt.is_not_null())
                // Strict `<` matches the trait contract documented in
                // `ConversionRepo::soft_delete_resolved_older_than`
                // (`resolved_at < cutoff`) and the fake's predicate in
                // `test_support/repo.rs`; using `.lte` here would
                // silently soft-delete rows resolved exactly at the
                // cutoff instant in production while the fake (and
                // every test pinned against it) retained them, drifting
                // boundary-case retention assertions between paths.
                .add(conversion_requests::Column::ResolvedAt.lt(cutoff))
                .add(conversion_requests::Column::DeletedAt.is_null()),
        )
        .order_by(conversion_requests::Column::ResolvedAt, Order::Asc)
        .order_by(conversion_requests::Column::Id, Order::Asc)
        .limit(u64::from(batch_size))
        .all(&conn)
        .await
        .map_err(map_scope_err)?
        .into_iter()
        .map(|r| r.id)
        .collect();
    if candidate_ids.is_empty() {
        return Ok(0);
    }

    let res = conversion_requests::Entity::update_many()
        .col_expr(
            conversion_requests::Column::DeletedAt,
            Expr::value(Some(now)),
        )
        .filter(
            Condition::all()
                .add(conversion_requests::Column::Id.is_in(candidate_ids))
                // Re-assert eligibility on the UPDATE so a peer write
                // that resurrected a row (e.g. by clearing
                // `deleted_at` — currently impossible from the trait
                // surface, defensive in case of future ops tooling)
                // cannot be silently overwritten.
                .add(
                    conversion_requests::Column::Status.ne(ConversionStatus::Pending.as_smallint()),
                )
                .add(conversion_requests::Column::DeletedAt.is_null()),
        )
        .secure()
        .scope_with(scope)
        .exec(&conn)
        .await
        .map_err(map_scope_err)?;
    Ok(res.rows_affected)
}

// ---------------------------------------------------------------------------
// Trait dispatch.
// ---------------------------------------------------------------------------

#[async_trait]
impl ConversionRepo for ConversionRepoImpl {
    async fn insert_pending(
        &self,
        scope: &AccessScope,
        new: &NewConversionRequest,
    ) -> Result<ConversionRequest, DomainError> {
        insert_pending(self, scope, new).await
    }

    async fn find_by_id(
        &self,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<ConversionRequest>, DomainError> {
        find_by_id(self, scope, id).await
    }

    async fn find_pending_for_tenant(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
    ) -> Result<Option<ConversionRequest>, DomainError> {
        find_pending_for_tenant(self, scope, tenant_id).await
    }

    async fn __transition_pending_to_approved_test_only(
        &self,
        scope: &AccessScope,
        request_id: Uuid,
        approved_by: Uuid,
        resolved_at: OffsetDateTime,
        comment: Option<String>,
    ) -> Result<ConversionRequest, DomainError> {
        __transition_pending_to_approved_test_only(
            self,
            scope,
            request_id,
            approved_by,
            resolved_at,
            comment,
        )
        .await
    }

    async fn apply_conversion_approval(
        &self,
        scope: &AccessScope,
        input: ApplyConversionApprovalInput,
    ) -> Result<ConversionRequest, DomainError> {
        apply_conversion_approval(self, scope, input).await
    }

    async fn transition_pending_to_cancelled(
        &self,
        scope: &AccessScope,
        request_id: Uuid,
        cancelled_by: Uuid,
        resolved_at: OffsetDateTime,
        comment: Option<String>,
    ) -> Result<ConversionRequest, DomainError> {
        transition_pending_to_cancelled(self, scope, request_id, cancelled_by, resolved_at, comment)
            .await
    }

    async fn transition_pending_to_rejected(
        &self,
        scope: &AccessScope,
        request_id: Uuid,
        rejected_by: Uuid,
        resolved_at: OffsetDateTime,
        comment: Option<String>,
    ) -> Result<ConversionRequest, DomainError> {
        transition_pending_to_rejected(self, scope, request_id, rejected_by, resolved_at, comment)
            .await
    }

    async fn transition_pending_to_expired(
        &self,
        scope: &AccessScope,
        request_id: Uuid,
        resolved_at: OffsetDateTime,
    ) -> Result<ConversionRequest, DomainError> {
        transition_pending_to_expired(self, scope, request_id, resolved_at).await
    }

    async fn list_own_for_tenant(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ConversionRequest>, DomainError> {
        list_own_for_tenant(self, scope, tenant_id, query).await
    }

    async fn list_inbound_for_parent(
        &self,
        scope: &AccessScope,
        parent_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ConversionRequest>, DomainError> {
        list_inbound_for_parent(self, scope, parent_id, query).await
    }

    async fn get_own_for_tenant(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        request_id: Uuid,
    ) -> Result<Option<ConversionRequest>, DomainError> {
        get_own_for_tenant(self, scope, tenant_id, request_id).await
    }

    async fn get_inbound_for_parent(
        &self,
        scope: &AccessScope,
        parent_id: Uuid,
        request_id: Uuid,
    ) -> Result<Option<ConversionRequest>, DomainError> {
        get_inbound_for_parent(self, scope, parent_id, request_id).await
    }

    async fn query_expired(
        &self,
        scope: &AccessScope,
        cutoff: OffsetDateTime,
        batch_size: u32,
    ) -> Result<Vec<ConversionRequest>, DomainError> {
        query_expired(self, scope, cutoff, batch_size).await
    }

    async fn soft_delete_resolved_older_than(
        &self,
        scope: &AccessScope,
        cutoff: OffsetDateTime,
        now: OffsetDateTime,
        batch_size: u32,
    ) -> Result<u64, DomainError> {
        soft_delete_resolved_older_than(self, scope, cutoff, now, batch_size).await
    }
}

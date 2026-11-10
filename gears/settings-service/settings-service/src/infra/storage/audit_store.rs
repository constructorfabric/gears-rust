// @cpt-dod:cpt-cf-settings-service-dod-audit-store-transactional-sink:p1
// @cpt-dod:cpt-cf-settings-service-dod-audit-store-retention:p1
//! The R1 `AuditSink`: the gear's own `audit_records` table, written in the
//! mutation's transaction, read back for the per-(setting, scope) history, and
//! pruned by retention and nothing else.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Query};
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use time::{Duration, OffsetDateTime};
use toolkit_db::odata::{
    FieldToColumn, LimitCfg, ODataFieldMapping, paginate_odata, parse_cursor_value,
};
use toolkit_db::secure::{DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt};
use toolkit_odata::filter::{FieldKind, FilterField};
use toolkit_odata::{ODataQuery, Page, SortDir};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::audit::{
    ActorClassification, AuditOperation, AuditOutcome, AuditRecord, AuditSink, AuditValue,
    StoredAuditRecord,
};
use crate::domain::error::DomainError;
use crate::domain::metric_labels::AuditKind;
use crate::domain::odata::Listing;
#[cfg(test)]
use crate::domain::ports::NoMetrics;
use crate::domain::ports::SecurityMetrics;
use crate::domain::resolution::SUBTREE_BUDGET;
use crate::infra::storage::entity::audit_record::{self, Entity as AuditEntity};
use crate::infra::storage::listing::list_counted;

/// Page bounds of the history read.
const HISTORY_LIMIT_CFG: LimitCfg = LimitCfg {
    default: 50,
    max: 200,
};

/// The store. Every operation takes its connection; the only state is the
/// port the appends are counted on.
#[derive(Clone)]
pub struct AuditStore {
    metrics: Arc<dyn SecurityMetrics>,
}

impl AuditStore {
    /// A store whose appends are counted on `metrics`.
    #[must_use]
    pub fn new(metrics: Arc<dyn SecurityMetrics>) -> Self {
        Self { metrics }
    }
}

/// A store that counts nothing: the test binding. Production code builds the
/// store with the counting port in `init`; it never binds this one.
#[cfg(test)]
impl Default for AuditStore {
    fn default() -> Self {
        Self::new(Arc::new(NoMetrics))
    }
}

impl std::fmt::Debug for AuditStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditStore").finish_non_exhaustive()
    }
}

fn unavailable(err: impl std::fmt::Display) -> DomainError {
    DomainError::dependency_unavailable("audit store", "complete the operation", err)
}

fn image_to_json(image: Option<&AuditValue>) -> Option<serde_json::Value> {
    image.map(|v| serde_json::to_value(v).unwrap_or(serde_json::Value::Null))
}

/// The stored image back into the domain. An absent column is an absent
/// image; a column that holds something the domain cannot read is an
/// integrity fault of the record, reported as such — an image is evidence of
/// what changed, and reading it as "no image" would erase that evidence
/// without a sign, the same way an unknown operation is refused rather than
/// guessed.
fn image_from_json(
    record: Uuid,
    which: &str,
    json: Option<serde_json::Value>,
) -> Result<Option<AuditValue>, DomainError> {
    json.map(|v| {
        serde_json::from_value(v).map_err(|err| DomainError::Internal {
            diagnostic: format!(
                "audit record {record} carries a {which} that does not decode: {err}"
            ),
        })
    })
    .transpose()
}

fn to_domain(model: audit_record::Model) -> Result<StoredAuditRecord, DomainError> {
    let corrupt = |what: &str, raw: &str| DomainError::Internal {
        diagnostic: format!(
            "audit record {} carries an unknown {what} `{raw}`",
            model.id
        ),
    };
    Ok(StoredAuditRecord {
        id: model.id,
        declaration_key: model.declaration_key,
        tenant_id: model.tenant_id,
        operation: AuditOperation::parse(&model.operation)
            .ok_or_else(|| corrupt("operation", &model.operation))?,
        actor: model.actor,
        actor_classification: ActorClassification::parse(&model.actor_classification)
            .ok_or_else(|| corrupt("actor classification", &model.actor_classification))?,
        actor_tenant_id: model.actor_tenant_id,
        pre_image: image_from_json(model.id, "pre-image", model.pre_value)?,
        post_image: image_from_json(model.id, "post-image", model.post_value)?,
        outcome: AuditOutcome::parse(&model.outcome)
            .ok_or_else(|| corrupt("outcome", &model.outcome))?,
        request_id: model.request_id,
        change_set_id: model.change_set_id,
        occurred_at: model.occurred_at,
        retain_until: model.retain_until,
        change_ref: model.change_ref,
        detail: model.detail,
        instance_id: model.instance_id,
        instance_label: model.instance_label,
    })
}

/// The bind parameters a subtree history statement carries beside its tenant
/// list: the key, the keyset cursor's values and the page size, with
/// room to spare for what the caller's access scope adds.
const SUBTREE_STATEMENT_HEADROOM: usize = 64;

/// The fewest bind parameters one statement may carry on a backend this gear
/// runs on: `SQLite`'s default `SQLITE_MAX_VARIABLE_NUMBER`. `PostgreSQL`'s
/// wire protocol counts them in sixteen bits and takes 65 535.
const BIND_PARAMETER_FLOOR: usize = 32_766;

// The subtree history names every tenant of the walk in an `IN` list: the
// target and at most the subtree budget of descendants. The statement carries
// the list twice — once for the records it lists, once for the change records
// a report is tested against (`reports_listed_apart`) — and both fit one
// statement on both backends, so the list is never chunked — chunks would each
// need their own page and a merge to stay newest first. A budget raised past
// the floor fails the build here instead of a statement at run time.
const _: () =
    assert!(2 * (SUBTREE_BUDGET + 1) + SUBTREE_STATEMENT_HEADROOM <= BIND_PARAMETER_FLOOR);

/// Which result set a history cursor pages: one scope's records, or the
/// records of a tenant and of the tenants below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryMode {
    /// The history of one `(setting, scope)` pair.
    Scope,
    /// The history of a setting at a tenant and across its subtree.
    Subtree,
}

/// The cursor binding of one history: the `(declaration_key, tenant)` pair
/// and the mode. The two modes of one pair are two result sets, so a cursor
/// of one is refused by the other as a cursor of another pair is.
///
/// The single-scope binding hashes the pair alone, as it did before the
/// subtree mode existed, so a cursor minted then still continues its history.
fn history_binding(declaration_key: &str, tenant_id: Uuid, mode: HistoryMode) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    declaration_key.hash(&mut hasher);
    tenant_id.hash(&mut hasher);
    if mode == HistoryMode::Subtree {
        "descendants".hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

/// The page request of a history read: newest first, the caller's `limit` and
/// `cursor`, and the binding the cursor must carry.
fn history_page_query(query: &ODataQuery, binding: String) -> ODataQuery {
    ODataQuery {
        filter: None,
        order: toolkit_odata::ODataOrderBy(vec![toolkit_odata::OrderKey {
            field: "occurred_at".to_owned(),
            dir: SortDir::Desc,
        }]),
        limit: query.limit,
        cursor: query.cursor.clone(),
        filter_hash: Some(binding),
        select: None,
    }
}

/// A failed page read as the history reports it. A cursor that does not
/// decode or was minted for another history, and a limit out of range, are
/// the caller's to correct. The database failing is not, and is an internal
/// fault, as the platform maps a database error: the pager hands it over as
/// text only, so nothing tells an outage from any other failure, and the text
/// stays in the diagnostic, which the caller is not shown.
fn page_error(err: &toolkit_odata::Error) -> DomainError {
    use toolkit_odata::Error;
    match err {
        Error::Db(_) => DomainError::Internal {
            diagnostic: err.to_string(),
        },
        // The pager was built without what the history's fixed order needs:
        // a fault of this build, not of the request.
        Error::ParsingUnavailable(_) => DomainError::Internal {
            diagnostic: format!("the audit history cannot be paged: {err}"),
        },
        Error::InvalidFilter(_)
        | Error::InvalidOrderByField(_)
        | Error::OrderMismatch
        | Error::FilterMismatch
        | Error::InvalidCursor
        | Error::InvalidLimit
        | Error::OrderWithCursor
        | Error::CursorInvalidBase64
        | Error::CursorInvalidJson
        | Error::CursorInvalidVersion
        | Error::CursorInvalidKeys
        | Error::CursorInvalidFields
        | Error::CursorInvalidDirection => DomainError::Validation {
            field: "query".to_owned(),
            code: crate::field::ODATA_QUERY,
            message: err.to_string(),
        },
    }
}

/// The orderable surface of the history read: newest first, ties broken by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuditFilterField {
    /// When the record was written.
    OccurredAt,
    /// The row identity, as the tiebreaker.
    Id,
}

impl FilterField for AuditFilterField {
    const FIELDS: &'static [Self] = &[Self::OccurredAt, Self::Id];

    fn name(&self) -> &'static str {
        match self {
            Self::OccurredAt => "occurred_at",
            Self::Id => "id",
        }
    }

    fn kind(&self) -> FieldKind {
        match self {
            Self::OccurredAt => FieldKind::DateTimeUtc,
            Self::Id => FieldKind::Uuid,
        }
    }
}

/// Column mapping for the history page.
pub struct AuditODataMapper;

impl FieldToColumn<AuditFilterField> for AuditODataMapper {
    type Column = audit_record::Column;

    fn map_field(field: AuditFilterField) -> audit_record::Column {
        match field {
            AuditFilterField::OccurredAt => audit_record::Column::OccurredAt,
            AuditFilterField::Id => audit_record::Column::Id,
        }
    }
}

impl ODataFieldMapping<AuditFilterField> for AuditODataMapper {
    type Entity = AuditEntity;

    fn extract_cursor_value(
        model: &audit_record::Model,
        field: AuditFilterField,
    ) -> sea_orm::Value {
        match field {
            AuditFilterField::OccurredAt => model.occurred_at.into(),
            AuditFilterField::Id => model.id.into(),
        }
    }
}

#[async_trait]
impl AuditSink for AuditStore {
    async fn append<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        record: AuditRecord,
    ) -> Result<(), DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-4
        let kind = if record.operation == AuditOperation::SecretUse {
            AuditKind::SecretUse
        } else {
            AuditKind::Mutation
        };
        let active = audit_record::ActiveModel {
            id: Set(record.record_id.unwrap_or_else(Uuid::new_v4)),
            resource: Set(record.resource),
            declaration_key: Set(record.declaration_key),
            tenant_id: Set(record.tenant_id),
            operation: Set(record.operation.as_str().to_owned()),
            actor: Set(record.actor),
            actor_classification: Set(record.actor_classification.as_str().to_owned()),
            // @cpt-begin:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-8
            // Set once, here: the store is append-only, so no later write can
            // move who a record was acted from.
            actor_tenant_id: Set(record.actor_tenant_id),
            // @cpt-end:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-8
            pre_value: Set(image_to_json(record.pre_image.as_ref())),
            post_value: Set(image_to_json(record.post_image.as_ref())),
            outcome: Set(record.outcome.as_str().to_owned()),
            request_id: Set(record.request_id),
            change_set_id: Set(record.change_set_id),
            change_ref: Set(record.change_ref),
            detail: Set(record.detail),
            instance_id: Set(record.instance_id),
            instance_label: Set(record.instance_label),
            // The shared clock, aligned to what Postgres keeps: both backends
            // then hold the same instant, as for every other timestamp column,
            // and the history cursor minted from it means the same on either.
            occurred_at: Set(crate::infra::storage::clock::now()),
            retain_until: Set(record.retain_until),
        };
        // @cpt-end:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-4
        // @cpt-begin:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-5
        // @cpt-begin:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-6
        // @cpt-begin:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-7
        // Inside the caller's transaction, on the scoped write path. A failure
        // here is unavailability: the caller propagates it and the transaction
        // rolls back, so the change it audits never commits without it. Nothing
        // else is tracked — the record lives or dies with the mutation.
        toolkit_db::secure::secure_insert::<AuditEntity>(active, scope, conn)
            .await
            .map_err(unavailable)?;
        // @cpt-end:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-7
        // @cpt-end:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-6
        // @cpt-end:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-5
        // @cpt-begin:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-9
        // Counted on the successful insert, inside the mutation's transaction: a
        // failed insert counts nothing, but a transaction that rolls back
        // afterwards overcounts by the records already appended (the DESIGN
        // accepts this).
        self.metrics.audit_event(kind);
        Ok(())
        // @cpt-end:cpt-cf-settings-service-algo-audit-store-append:p1:inst-as-append-9
    }
}

/// The statement `reports_for` runs, before the scope: the `activation`
/// records of `declaration_key` answering any of `change_refs`. Public so the
/// PostgreSQL suite plans the statement the gear emits, not a copy of it.
#[doc(hidden)]
#[must_use]
pub fn reports_select(declaration_key: &str, change_refs: &[Uuid]) -> sea_orm::Select<AuditEntity> {
    AuditEntity::find()
        .filter(audit_record::Column::Operation.eq(AuditOperation::Activation.as_str()))
        .filter(audit_record::Column::DeclarationKey.eq(declaration_key))
        .filter(audit_record::Column::ChangeRef.is_in(change_refs.iter().copied()))
}

/// Which records a history lists as rows of their own: every record but a
/// report whose change record is among the history's records, which is attached
/// under that change instead. `in_history` says, of the change record's tenant
/// column, whether that tenant is one the history lists; a change record with
/// no tenant is in every history of its setting.
///
/// The test is part of the page query — so the page is cut, and a total
/// counted, after it, and no page is ever shortened — and it is an existence
/// test on the change record itself: a report whose change retention has
/// removed finds none, and so stays in the listing.
fn reports_listed_apart(
    declaration_key: &str,
    in_history: impl FnOnce(Expr) -> sea_orm::sea_query::SimpleExpr,
) -> sea_orm::Condition {
    // @cpt-begin:cpt-cf-settings-service-flow-activation-read-history:p1:inst-ar-history-3
    // @cpt-begin:cpt-cf-settings-service-flow-activation-read-history:p1:inst-ar-history-4
    let change = Alias::new("change_record");
    let written_here = Query::select()
        .expr(Expr::val(1))
        .from_as(AuditEntity, change.clone())
        .and_where(
            Expr::col((change.clone(), audit_record::Column::Id))
                .equals((AuditEntity, audit_record::Column::ChangeRef)),
        )
        .and_where(
            Expr::col((change.clone(), audit_record::Column::DeclarationKey)).eq(declaration_key),
        )
        .and_where(
            in_history(Expr::col((change.clone(), audit_record::Column::TenantId)))
                .or(Expr::col((change, audit_record::Column::TenantId)).is_null()),
        )
        .to_owned();
    sea_orm::Condition::any()
        .add(audit_record::Column::Operation.ne(AuditOperation::Activation.as_str()))
        .add(audit_record::Column::ChangeRef.is_null())
        .add(Expr::exists(written_here).not())
    // @cpt-end:cpt-cf-settings-service-flow-activation-read-history:p1:inst-ar-history-4
    // @cpt-end:cpt-cf-settings-service-flow-activation-read-history:p1:inst-ar-history-3
}

impl AuditStore {
    /// The history of one setting at one scope, newest first, cursor-paginated,
    /// with how many records the pair holds in all.
    ///
    /// An index lookup on `(declaration_key, tenant_id)`; `query` contributes
    /// only `limit` and `cursor`, the order being fixed. A read, so it needs
    /// no store — nothing is appended, nothing counted.
    ///
    /// # Errors
    /// [`DomainError::Validation`] on a malformed cursor;
    /// [`DomainError::Internal`] when the database fails the read; [`DomainError`]
    /// when a record does not decode.
    pub async fn history<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        declaration_key: &str,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Listing<StoredAuditRecord>, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-audit-store-history:p1:inst-as-hist-7
        // The scope's own records, plus the setting's scopeless ones. A
        // declaration event belongs to no tenant and would otherwise be
        // invisible from every scope — including the one the reader is asking
        // about — yet "who defined this setting, and when" is part of the same
        // story as "who changed its value here". `tenant_id = $1` is never true
        // for NULL, so the branch has to be explicit.
        let base = AuditEntity::find()
            .filter(audit_record::Column::DeclarationKey.eq(declaration_key))
            .filter(
                sea_orm::Condition::any()
                    .add(audit_record::Column::TenantId.eq(tenant_id))
                    .add(audit_record::Column::TenantId.is_null()),
            );
        // @cpt-begin:cpt-cf-settings-service-flow-activation-read-history:p1:inst-ar-history-2
        // A report whose change record is among this history's records is
        // attached under that change, never listed beside it.
        let base = base.filter(reports_listed_apart(declaration_key, |change_tenant| {
            change_tenant.eq(tenant_id)
        }));
        // @cpt-end:cpt-cf-settings-service-flow-activation-read-history:p1:inst-ar-history-2
        // Bound to the pair this history pages: a cursor minted for another
        // setting's or another scope's history, or for the subtree history of
        // the same pair, carries another binding and is refused, instead of
        // applying its boundary here.
        let paged = history_page_query(
            query,
            history_binding(declaration_key, tenant_id, HistoryMode::Scope),
        );
        let page = list_counted::<AuditFilterField, AuditODataMapper, _, _, _, _>(
            base,
            scope,
            conn,
            &paged,
            ("id", SortDir::Desc),
            HISTORY_LIMIT_CFG,
            |m: audit_record::Model| m,
        )
        .await
        .map_err(|err| page_error(&err))?;
        // @cpt-end:cpt-cf-settings-service-flow-audit-store-history:p1:inst-as-hist-7
        let items = page
            .items
            .into_iter()
            .map(to_domain)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Listing {
            items,
            page_info: page.page_info,
            total_count: page.total_count,
        })
    }

    /// The history of one setting at `target` and at each of `descendants`,
    /// in one list: newest first, ties broken by id, cursor-paginated.
    ///
    /// The setting's scopeless definition records are in it once, as they are
    /// in every single scope's history. No total is counted: the count would
    /// read every record of the subtree to say a number a walk of this shape
    /// does not need, so the page comes back alone.
    ///
    /// `descendants` is the caller's bounded walk of the target's subtree — at
    /// most the subtree budget of tenants, which one `IN` list holds on either
    /// backend (see the assertion beside [`BIND_PARAMETER_FLOOR`]). The read
    /// is meant to be served by `idx_audit_key_recent`, which holds one
    /// setting's records already in the order the page takes them; the plan
    /// has not been measured on a large `PostgreSQL` table.
    ///
    /// `query` contributes only `limit` and `cursor`. The cursor is bound to
    /// the key, the target and the mode: one minted by [`Self::history`], or
    /// for another target's subtree, is refused. A read, as [`Self::history`]
    /// is, so it needs no store either.
    ///
    /// # Errors
    /// [`DomainError::Validation`] on a malformed or foreign cursor;
    /// [`DomainError::Internal`] when the database fails the read; [`DomainError`]
    /// when a record does not decode.
    pub async fn history_subtree<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        declaration_key: &str,
        target: Uuid,
        descendants: &[Uuid],
        query: &ODataQuery,
    ) -> Result<Page<StoredAuditRecord>, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-audit-store-history:p1:inst-as-hist-7
        // The target is always one of the tenants read, whatever the walk
        // found below it; the definition records ride along through the
        // explicit `IS NULL` branch, as in the single-scope read.
        let tenants: Vec<Uuid> = std::iter::once(target)
            .chain(descendants.iter().copied())
            .collect();
        let mut base = AuditEntity::find()
            .filter(audit_record::Column::DeclarationKey.eq(declaration_key))
            .filter(
                sea_orm::Condition::any()
                    .add(audit_record::Column::TenantId.is_in(tenants.iter().copied()))
                    .add(audit_record::Column::TenantId.is_null()),
            )
            // As in the single-scope read, over every tenant this list holds: a
            // report whose change record is in the list is attached under that
            // change, never listed beside it.
            .filter(reports_listed_apart(declaration_key, |change_tenant| {
                change_tenant.is_in(tenants.iter().copied())
            }));
        // The pager spells the keyset as `occurred_at < c OR (occurred_at = c
        // AND id < i)`, a disjunction an index range cannot start from, so a
        // deep page would walk the setting's newer records again to reach its
        // own. The cursor's instant is repeated here as a plain bound on the
        // leading order column. The keyset implies it, so the rows are the
        // same; a cursor whose instant does not parse adds nothing and is
        // left for the pager to refuse.
        if let Some(cursor) = &query.cursor
            && let Some(Ok(instant)) = cursor
                .k
                .first()
                .map(|at| parse_cursor_value(FieldKind::DateTimeUtc, at))
        {
            base = base.filter(if cursor.d == "bwd" {
                audit_record::Column::OccurredAt.gte(instant)
            } else {
                audit_record::Column::OccurredAt.lte(instant)
            });
        }
        let paged = history_page_query(
            query,
            history_binding(declaration_key, target, HistoryMode::Subtree),
        );
        let page = paginate_odata::<AuditFilterField, AuditODataMapper, _, _, _, _>(
            base.secure().scope_with(scope),
            conn,
            &paged,
            ("id", SortDir::Desc),
            HISTORY_LIMIT_CFG,
            |m: audit_record::Model| m,
        )
        .await
        .map_err(|err| page_error(&err))?;
        // @cpt-end:cpt-cf-settings-service-flow-audit-store-history:p1:inst-as-hist-7
        let items = page
            .items
            .into_iter()
            .map(to_domain)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Page {
            items,
            page_info: page.page_info,
        })
    }

    /// The `activation` records of `declaration_key` answering any of the
    /// `change_refs`, whatever their tenant, in one statement through the
    /// partial `idx_audit_change_ref`, on the caller's scope.
    ///
    /// Unordered: the caller groups and orders them. A record whose stored
    /// outcome is unknown fails the read as an integrity error rather than
    /// being dropped or shown with a guessed outcome.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the read fails; [`DomainError::Internal`]
    /// on a record that does not decode.
    pub async fn reports_for<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        declaration_key: &str,
        change_refs: &[Uuid],
    ) -> Result<Vec<StoredAuditRecord>, DomainError> {
        // The page's own caller short-circuits an empty page; the guard here
        // keeps the statement from ever being built for no ids.
        if change_refs.is_empty() {
            return Ok(Vec::new());
        }
        // @cpt-begin:cpt-cf-settings-service-algo-activation-read-attach:p1:inst-ar-attach-2
        // @cpt-begin:cpt-cf-settings-service-algo-activation-read-attach:p1:inst-ar-attach-3
        let rows = reports_select(declaration_key, change_refs)
            .secure()
            .scope_with(scope)
            .all(conn)
            .await
            .map_err(unavailable)?;
        rows.into_iter().map(to_domain).collect()
        // @cpt-end:cpt-cf-settings-service-algo-activation-read-attach:p1:inst-ar-attach-3
        // @cpt-end:cpt-cf-settings-service-algo-activation-read-attach:p1:inst-ar-attach-2
    }

    /// Delete at most `limit` of the records past their retention horizon,
    /// returning how many.
    ///
    /// The only delete the table ever sees: rows with an explicit `retain_until`
    /// behind `now`, found through `idx_audit_retention`, and rows without one
    /// whose `occurred_at` plus the configured default is behind `now`, found
    /// through `idx_audit_default_horizon`. Bounded, so one call is one short
    /// statement and a backlog is worked off over several, each its own commit;
    /// fewer than `limit` deleted means nothing expired is left.
    ///
    /// # Errors
    /// [`DomainError`] when the delete fails.
    pub async fn prune_expired<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        now: OffsetDateTime,
        default_retention: Duration,
        limit: u64,
    ) -> Result<u64, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-audit-store-retention:p1:inst-as-ret-3
        let default_cutoff = now - default_retention;
        let expired = sea_orm::Condition::any()
            .add(
                sea_orm::Condition::all()
                    .add(audit_record::Column::RetainUntil.is_not_null())
                    .add(audit_record::Column::RetainUntil.lt(now)),
            )
            .add(
                sea_orm::Condition::all()
                    .add(audit_record::Column::RetainUntil.is_null())
                    .add(audit_record::Column::OccurredAt.lt(default_cutoff)),
            );
        // Two statements, each on its own index. The batch's ids first, through
        // the two partial horizon indexes; unordered on purpose, since any
        // expired record may go in any batch and a sort would make each one
        // gather every expired row. Then the delete by that id list, through
        // the primary key. One `DELETE … WHERE id IN (subquery)` is what
        // PostgreSQL plans as a scan of the whole table joined to the batch —
        // measured on three million rows at 145 ms a batch against 11 ms for
        // the two statements, and growing with the table where these do not.
        let ids: Vec<Uuid> = AuditEntity::find()
            .filter(expired)
            .secure()
            .scope_with(scope)
            .limit(limit)
            .project_all(conn, |q| {
                q.select_only()
                    .column(audit_record::Column::Id)
                    .into_model::<IdRow>()
            })
            .await
            .map_err(unavailable)?
            .into_iter()
            .map(|row| row.id)
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        // A concurrent pass may take some of these first; the count says so.
        let outcome = AuditEntity::delete_many()
            .filter(audit_record::Column::Id.is_in(ids))
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(unavailable)?;
        Ok(outcome.rows_affected)
        // @cpt-end:cpt-cf-settings-service-algo-audit-store-retention:p1:inst-as-ret-3
    }

    /// Write the configured retention where the database's trigger reads it,
    /// so the trigger refuses deleting a record younger than it, not only one
    /// younger than the platform minimum. Written before every retention pass,
    /// which keeps it current with the configuration and retries a failed
    /// write on the next pass.
    ///
    /// One statement: the row is seeded by a migration, so this only ever
    /// updates it and two replicas' passes have nothing to race for. A row
    /// that is not there is a schema the migrations did not produce.
    ///
    /// # Errors
    /// [`DomainError`] when the write fails, `days` does not fit the column, or
    /// the seeded row is missing.
    pub async fn record_retention<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        days: u32,
    ) -> Result<(), DomainError> {
        use crate::infra::storage::entity::audit_policy::{self, Entity as PolicyEntity};
        let days = i32::try_from(days).map_err(|_| DomainError::Internal {
            diagnostic: format!("an audit retention of {days} days does not fit the policy"),
        })?;
        let now = crate::infra::storage::clock::now();
        let updated = PolicyEntity::update_many()
            .col_expr(
                audit_policy::Column::RetentionDays,
                sea_orm::sea_query::Expr::value(days),
            )
            .col_expr(
                audit_policy::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(now),
            )
            .filter(audit_policy::Column::Id.eq(1_i16))
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(unavailable)?;
        if updated.rows_affected == 0 {
            return Err(DomainError::Internal {
                diagnostic: "the audit retention policy row the migrations seed is missing"
                    .to_owned(),
            });
        }
        Ok(())
    }

    /// The retention the trigger currently reads, if the gear has written one.
    ///
    /// # Errors
    /// [`DomainError`] when the read fails.
    pub async fn recorded_retention<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
    ) -> Result<Option<u32>, DomainError> {
        use crate::infra::storage::entity::audit_policy::Entity as PolicyEntity;
        let row = PolicyEntity::find()
            .secure()
            .scope_with(scope)
            .one(conn)
            .await
            .map_err(unavailable)?;
        Ok(row.and_then(|r| u32::try_from(r.retention_days).ok()))
    }

    /// Every record of one change set, for callers that retrieve them together.
    ///
    /// # Errors
    /// [`DomainError`] when the read fails.
    pub async fn by_change_set<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        change_set_id: Uuid,
    ) -> Result<Vec<StoredAuditRecord>, DomainError> {
        let rows = AuditEntity::find()
            .filter(audit_record::Column::ChangeSetId.eq(change_set_id))
            .secure()
            .scope_with(scope)
            .all(conn)
            .await
            .map_err(unavailable)?;
        rows.into_iter().map(to_domain).collect()
    }
}

/// One record's id, the only column a retention batch selects.
#[derive(sea_orm::FromQueryResult)]
struct IdRow {
    id: Uuid,
}

#[cfg(test)]
#[path = "audit_store_tests.rs"]
mod audit_store_tests;

//! Transport-neutral, database-backed registry service (SPEC §8.4).
//! Submissions are accepted here and admitted by the outbox.
//! P0 managed entities are unrestricted, but ports already accept an access scope.

use std::collections::BTreeMap;
use std::num::NonZeroU8;
use std::sync::Arc;

use gts::{GtsId, GtsIdPattern};
use serde_json::value::RawValue;
use time::OffsetDateTime;
use toolkit_db::secure::{AccessScope, ScopeError};
use toolkit_db::{Db, DbError, legacy::DBProvider};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::config::TypesRegistryConfig;
use crate::domain::admission::acceptance::{
    AcceptanceContext, AcceptanceError, accept, accept_deletion,
};
use crate::domain::admission::worker::{Tuning, WorkerError, run_operation};
use crate::domain::admission::{
    Accepted, OperationDispatch, StoredFailure, SubmitRequest, UnreadableFailure,
};
pub use crate::domain::admission::{DeleteRequest, DeleteTarget};
use crate::domain::caller::CallerContext;
use crate::domain::enums::{
    EntityKind, LifecycleFilter, LifecycleStatus, OperationItemStatus, OperationKind,
    OperationStatus, Ownership, OwnershipScope,
};
pub use crate::domain::key::{EntityKey, MAX_KEY_LEN};
use crate::domain::policy::RegistrationPolicy;
use crate::domain::ports::metrics::AdmissionMetrics;
use crate::domain::ports::{
    CurrentReadRow, EntityRow, ListFilter, PageRequest, Stores, snapshot_read,
};
use crate::domain::selection::{EntityField, FieldSelection};
use crate::domain::validator::{IfNoneMatch, MAX_VALIDATOR_LEN, Validator};

/// One operation and its per-candidate outcomes, as a caller polls it.
#[domain_model]
#[derive(Clone, Debug)]
pub struct OperationRecord {
    pub operation_id: Uuid,
    pub kind: OperationKind,
    pub dry_run: bool,
    pub status: OperationStatus,
    pub created_at: OffsetDateTime,
    pub started_at: Option<OffsetDateTime>,
    pub completed_at: Option<OffsetDateTime>,
    pub items: Vec<OperationItemRecord>,
}

/// One candidate's durable outcome.
#[domain_model]
#[derive(Clone, Debug)]
pub struct OperationItemRecord {
    pub key: EntityKey,
    pub status: OperationItemStatus,
    pub resource_version: Option<i64>,
    pub error: Option<Result<StoredFailure, UnreadableFailure>>,
}

/// Projected by the selection: an optional field is `Some` only when selected and
/// applicable; a selected JSON `null` is `Some` holding the text `null`. Documents
/// are the stored canonical text, validated but never parsed into a tree.
#[domain_model]
#[derive(Clone, Debug)]
pub struct EntityRecord {
    pub gts_id: String,
    pub gts_uuid: Uuid,
    pub kind: EntityKind,
    pub origin: Option<ManagedOrigin>,
    pub lifecycle_status: LifecycleStatus,
    pub ownership: Ownership,
    pub content: Option<Box<RawValue>>,
    pub resolved_schema: Option<Box<RawValue>>,
    pub effective_traits: Option<Box<RawValue>>,
    pub effective_traits_schema: Option<Box<RawValue>>,
    /// Managed Type Schemas only: how the current revision was admitted.
    pub provenance: Option<Provenance>,
}

/// Admission metadata of the current revision, selected as one group.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Provenance {
    /// Whether an applicable cross-minor compatibility check was deliberately waived
    /// with `skip_compatibility_check` (ADR-0004). `false` is not evidence that a
    /// check ran.
    pub compatibility_check_skipped: bool,
}

/// Where a managed entity's current state came from.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManagedOrigin {
    pub resource_version: i64,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// One key's read result; absence is an answer, not a failure. Every answer but
/// `NotFound` carries the current validator (RFC 9110 §15.4.5).
#[domain_model]
#[derive(Clone, Debug)]
pub enum EntityLookup {
    Found {
        record: EntityRecord,
        etag: Validator,
    },
    /// The caller's condition matched, so no representation is returned.
    Unchanged {
        etag: Validator,
    },
    NotFound,
}

/// The registered pair returned for an active or deleted entity.
#[domain_model]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityIdentity {
    pub gts_id: String,
    pub gts_uuid: Uuid,
}

/// One key of a batch read; a condition makes just this key conditional.
#[domain_model]
#[derive(Clone, Debug)]
pub struct BatchGetItem {
    pub key: EntityKey,
    pub if_none_match: Option<IfNoneMatch>,
}

impl From<EntityKey> for BatchGetItem {
    fn from(key: EntityKey) -> Self {
        Self {
            key,
            if_none_match: None,
        }
    }
}

/// A key's answer decided inside the snapshot, before any document is read.
enum Answer {
    Found(i64, Validator),
    Unchanged(Validator),
    NotFound,
}

/// A discovery query, over active entities unless `lifecycle` says otherwise (D12).
///
/// No origin, availability or scope filter: each is out of P0 scope (SPEC §2) or a
/// tenant-plane input.
#[domain_model]
#[derive(Clone, Debug, Default)]
pub struct DiscoveryQuery {
    /// A GTS pattern: parsed by `gts-rust`, matched in SQL over stored segments.
    pub pattern: Option<String>,
    /// Exclusive keyset lower bound: the position the previous page stopped at.
    pub after: Option<String>,
    /// `None` takes `limits.page_size_default`; above `limits.page_size_max` is refused.
    pub limit: Option<u64>,
    pub kind: Option<EntityKind>,
    pub lifecycle: LifecycleFilter,
    /// Inclusive maximum number of GTS identifier segments.
    pub max_chain_depth: Option<NonZeroU8>,
    pub selection: FieldSelection,
}

/// One bounded discovery page and the position a caller resumes from.
#[domain_model]
#[derive(Clone, Debug)]
pub struct DiscoveryPage {
    pub items: Vec<EntityRecord>,
    /// The page size actually applied: the caller's `limit`, or
    /// `limits.page_size_default` where it named none. Returned rather than left
    /// for a transport adapter to restate, so REST and a future gRPC adapter
    /// cannot report different defaults for the same read.
    pub limit: u32,
    /// The last returned `gts_id` when another match exists, else `None`.
    pub next_after: Option<String>,
}

/// How many keys one batch read may name.
///
/// ponytail: ceiling C10 — **100, not DESIGN §3.3's 500.** DESIGN picked the
/// higher number so a reconciliation could read every identifier it might write
/// before selecting the at most `limits.batch_candidates` (100) it actually
/// submits. P0 gives that headroom up deliberately: one `found` result carries the
/// authored document plus D3's three materialized artifacts, and §3.2 bounds a
/// resolved document at 1 MB, so the ceiling is what bounds a single response —
/// 500 keys is a response this gear should never be asked to build. A
/// reconciliation that wants to inspect more identifiers than it writes pages its
/// reads instead, which the T29 helper owns. The upgrade path is that helper
/// plus a bound on response *bytes* rather than on keys; until then the key count
/// is the only bound there is.
///
/// A constant rather than a configuration key because §10.3's configuration is
/// fixed for P0. Equal to `limits.batch_candidates` today and still not the same
/// bound: a deployment that raises the write ceiling must not silently widen read
/// fan-out with it.
pub const MAX_BATCH_GET_KEYS: usize = 100;

/// What the service can fail with. One layer above the two admission halves, so a
/// transport adapter maps one type.
#[domain_model]
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error(transparent)]
    Acceptance(#[from] AcceptanceError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
    #[error("storage failure: {0}")]
    Storage(#[from] ScopeError),
    #[error("database failure: {0}")]
    Db(#[from] DbError),
    #[error("a stored entity is invalid: {0}")]
    CorruptDocument(String),
    /// A blocking task panicked or was cancelled; the source says which.
    #[error("a blocking task did not complete: {0}")]
    Blocking(#[source] tokio::task::JoinError),
    /// A batch read named no key at all, or more than [`MAX_BATCH_GET_KEYS`].
    #[error(
        "a batch read must name between 1 and {MAX_BATCH_GET_KEYS} keys; this one named {count}"
    )]
    BatchReadOutOfRange { count: usize },
    #[error("a key must be at most {MAX_KEY_LEN} bytes; this one is {len}")]
    KeyTooLong { len: usize },
    #[error("a validator must be at most {MAX_VALIDATOR_LEN} bytes; this one is {len}")]
    ValidatorTooLong { len: usize },
    /// `limit` outside `1..=limits.page_size_max` (D12).
    #[error("a page size must be between 1 and {max}; this request asked for {limit}")]
    PageSizeOutOfRange { limit: u64, max: u32 },
    /// The discovery pattern is not a GTS identifier pattern.
    #[error("the discovery pattern is not a GTS pattern: {message}")]
    InvalidPattern { message: String },
    /// A discovery cursor longer than any token this registry issues.
    #[error("a cursor must be at most 4096 bytes; this one is {len}")]
    CursorTooLong { len: usize },
    /// A cursor that will not decode, or that was issued for another query.
    #[error("the cursor cannot be used for this request: {detail}")]
    CursorNotUsable { detail: String },
    /// A page cursor would not serialize: a defect here, never the caller's.
    #[error("the registry could not construct a page cursor")]
    CursorUnencodable,
}

impl ServiceError {
    /// Return an exhaustive, log-safe cause kind without formatting sensitive data.
    #[must_use]
    pub const fn cause_kind(&self) -> &'static str {
        match self {
            Self::Acceptance(_) => "acceptance",
            Self::Worker(_) => "worker",
            Self::Storage(_) => "storage",
            Self::Db(_) => "database",
            Self::CorruptDocument(_) => "corrupt_document",
            Self::Blocking(_) => "blocking_task",
            Self::BatchReadOutOfRange { .. } => "batch_read_out_of_range",
            Self::KeyTooLong { .. } => "key_too_long",
            Self::ValidatorTooLong { .. } => "validator_too_long",
            Self::PageSizeOutOfRange { .. } => "page_size_out_of_range",
            Self::InvalidPattern { .. } => "invalid_pattern",
            Self::CursorTooLong { .. } => "cursor_too_long",
            Self::CursorNotUsable { .. } => "cursor_not_usable",
            Self::CursorUnencodable => "cursor_unencodable",
        }
    }
}

/// The database-backed registry service.
#[domain_model]
pub struct RegistryService {
    db: Db,
    /// Injected ports keep `SeaORM` out of the domain.
    stores: Arc<dyn Stores>,
    policy: RegistrationPolicy,
    config: TypesRegistryConfig,
    dispatch: Arc<dyn OperationDispatch>,
    /// The admission instruments (T16).
    metrics: Arc<dyn AdmissionMetrics>,
}

impl RegistryService {
    #[must_use]
    pub fn new(
        db: Db,
        stores: Arc<dyn Stores>,
        policy: RegistrationPolicy,
        config: TypesRegistryConfig,
        dispatch: Arc<dyn OperationDispatch>,
        metrics: Arc<dyn AdmissionMetrics>,
    ) -> Self {
        Self {
            db,
            stores,
            policy,
            config,
            dispatch,
            metrics,
        }
    }

    /// The configured limits, for a transport adapter's published contract.
    #[must_use]
    pub fn limits(&self) -> &crate::config::Limits {
        &self.config.limits
    }

    /// Admission budget, also used by the outbox leased handler.
    pub(crate) fn operation_timeout(&self) -> std::time::Duration {
        self.config.worker.operation_timeout
    }

    /// Delivery attempts the outbox handler may spend on one operation.
    pub(crate) fn max_delivery_attempts(&self) -> u32 {
        self.config.worker.max_delivery_attempts
    }

    /// Instruments for outcomes outside the service, such as outbox delivery.
    pub(crate) fn metrics(&self) -> &dyn AdmissionMetrics {
        self.metrics.as_ref()
    }

    /// Fail undecided items and terminalize the operation as a system failure.
    ///
    /// # Errors
    /// [`ServiceError::Storage`] or [`ServiceError::Db`] if the write fails, or
    /// [`ServiceError::Worker`] if the failure payload cannot be encoded.
    pub(crate) async fn record_system_failure(
        &self,
        operation_id: Uuid,
        now: OffsetDateTime,
        error_code: &'static str,
    ) -> Result<(), ServiceError> {
        let provider: DBProvider<ServiceError> = DBProvider::new(self.db.clone());
        let stores = Arc::clone(&self.stores);
        let scope = Self::scope();
        let payload = StoredFailure::system_failure(operation_id, error_code)
            .to_payload()
            .map_err(WorkerError::FailureUnencodable)?;
        provider
            .transaction(move |tx| {
                Box::pin(async move {
                    // One guarded statement fits the remaining lease and preserves outcomes.
                    stores
                        .fail_nonterminal_items(tx, &scope, operation_id, payload, now)
                        .await?;
                    // A system failure can move either pending or running operations.
                    stores
                        .mark_system_failed(tx, &scope, operation_id, now)
                        .await?;
                    Ok(())
                })
            })
            .await
    }

    /// See the module docs for the P0 `allow_all` scope.
    fn scope() -> AccessScope {
        AccessScope::allow_all()
    }

    /// Accept a submission and dispatch it durably; the outbox admits it.
    /// Acceptance and dispatch share one transaction, so a committed operation
    /// always has a driver.
    ///
    /// # Errors
    /// [`ServiceError::Acceptance`] for every synchronous refusal, including the
    /// fingerprint conflict.
    pub async fn submit(
        &self,
        _caller: CallerContext<'_>,
        request: &SubmitRequest,
        now: OffsetDateTime,
    ) -> Result<Accepted, ServiceError> {
        let provider: DBProvider<AcceptanceError> = DBProvider::new(self.db.clone());
        Ok(accept(
            &self.stores,
            &provider,
            &Self::scope(),
            &AcceptanceContext {
                policy: &self.policy,
                config: &self.config,
                metrics: &self.metrics,
            },
            &self.dispatch,
            request,
            now,
        )
        .await?)
    }

    /// Admit an operation, skipping completed work on redelivery.
    /// Cancellation is recoverable because candidate outcomes commit independently.
    ///
    /// # Errors
    /// [`ServiceError::Worker`] for infrastructure failures. Candidate refusals are
    /// recorded on items and return `Ok`.
    pub async fn admit(&self, operation_id: Uuid, now: OffsetDateTime) -> Result<(), ServiceError> {
        let worker: DBProvider<WorkerError> = DBProvider::new(self.db.clone());
        run_operation(
            &self.stores,
            &worker,
            &Self::scope(),
            Tuning {
                limits: &self.config.limits,
                worker: &self.config.worker,
                metrics: &self.metrics,
                allow_compatibility_force: self.config.allow_compatibility_force,
            },
            operation_id,
            now,
        )
        .await?;
        Ok(())
    }

    /// Submit a single or batch deletion through the shared admission path (SPEC §8.4).
    ///
    /// # Errors
    /// [`ServiceError::Acceptance`] for every synchronous refusal. An unknown
    /// Registry Reference is not one: its item fails in the worker.
    pub async fn delete(
        &self,
        _caller: CallerContext<'_>,
        request: &DeleteRequest,
        now: OffsetDateTime,
    ) -> Result<Accepted, ServiceError> {
        let provider: DBProvider<AcceptanceError> = DBProvider::new(self.db.clone());
        Ok(accept_deletion(
            &self.stores,
            &provider,
            &Self::scope(),
            &AcceptanceContext {
                policy: &self.policy,
                config: &self.config,
                metrics: &self.metrics,
            },
            &self.dispatch,
            request,
            now,
        )
        .await?)
    }

    /// Read one operation and its per-candidate outcomes.
    ///
    /// # Errors
    /// [`ServiceError::Storage`] for a read failure. An absent operation is
    /// `Ok(None)`, because "not found" is an answer rather than a fault.
    pub async fn operation(
        &self,
        _caller: CallerContext<'_>,
        id: Uuid,
    ) -> Result<Option<OperationRecord>, ServiceError> {
        self.operation_record(id).await
    }

    /// [`Self::operation`] for the registry's own driver, which acts for no caller.
    ///
    /// # Errors
    /// As [`Self::operation`].
    pub(crate) async fn operation_record(
        &self,
        id: Uuid,
    ) -> Result<Option<OperationRecord>, ServiceError> {
        let provider: DBProvider<ServiceError> = DBProvider::new(self.db.clone());
        let scope = Self::scope();
        let stores = Arc::clone(&self.stores);
        // Worker transactions write status and item outcomes separately; one
        // snapshot prevents combining states that never coexisted.
        let Some((operation, items)) = provider
            .transaction_with_config(snapshot_read(&self.db), move |tx| {
                Box::pin(async move {
                    let Some(operation) = stores.find_by_id(tx, &scope, id).await? else {
                        return Ok(None);
                    };
                    let items = stores.find_items(tx, &scope, id).await?;
                    Ok(Some((operation, items)))
                })
            })
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(OperationRecord {
            operation_id: operation.id,
            kind: operation.kind,
            dry_run: operation.dry_run,
            status: operation.status,
            created_at: operation.created_at,
            started_at: operation.started_at,
            completed_at: operation.completed_at,
            items: items
                .into_iter()
                .map(|item| {
                    let error = item.error_payload.as_deref().map(StoredFailure::parse);
                    OperationItemRecord {
                        key: item.key,
                        status: item.status,
                        resource_version: item.result_resource_version,
                        error,
                    }
                })
                .collect(),
        }))
    }

    /// Read one entity by identifier or Registry Reference, projected by
    /// `selection`.
    ///
    /// One key's [`Self::batch_get`], as `delete_entity` is one target's `delete`.
    /// Sharing the implementation is what makes the two surfaces agree: the key is
    /// classified once, an absent row is an absence on both, and an identifier that
    /// cannot exist is not validated by one surface and looked up by the other.
    /// DELETED tombstones stay exact-readable and only leave discovery.
    ///
    /// # Errors
    /// [`ServiceError::Storage`] for a read failure, or
    /// [`ServiceError::CorruptDocument`] for a stored entity that is not valid: a
    /// document that is not JSON, missing current state, or a tenant-owned row.
    pub async fn entity(
        &self,
        caller: CallerContext<'_>,
        key: &EntityKey,
        selection: FieldSelection,
    ) -> Result<Option<EntityRecord>, ServiceError> {
        Ok(match self.lookup(caller, key, selection, None).await? {
            EntityLookup::Found { record, .. } => Some(record),
            EntityLookup::Unchanged { .. } | EntityLookup::NotFound => None,
        })
    }

    /// [`Self::entity`], conditional on the caller's validators (SPEC §8.5).
    ///
    /// # Errors
    /// As [`Self::batch_get`].
    pub async fn lookup(
        &self,
        caller: CallerContext<'_>,
        key: &EntityKey,
        selection: FieldSelection,
        if_none_match: Option<IfNoneMatch>,
    ) -> Result<EntityLookup, ServiceError> {
        let item = BatchGetItem {
            key: key.clone(),
            if_none_match,
        };
        let mut results = self
            .batch_get(caller, std::slice::from_ref(&item), selection)
            .await?;
        Ok(results
            .pop()
            .map_or(EntityLookup::NotFound, |(_, lookup)| lookup))
    }

    /// Read a bounded set of keys, answering every one of them (DESIGN §3.3).
    ///
    /// Each result carries the key it answers; their order is not contractual
    /// (DESIGN §3.3), so a caller matches answers to questions by key. A key named
    /// twice collapses onto its first mention, condition included: the answer is
    /// per key, not per mention. The identifier and the Registry Reference of one
    /// row are **not** duplicates of each other — each is a key a caller asked
    /// about and each is answered.
    ///
    /// Constant in round trips, all in one snapshot; selected documents are fetched
    /// only for `Found` keys.
    ///
    /// # Errors
    /// [`ServiceError::BatchReadOutOfRange`] for an empty or over-long batch,
    /// [`ServiceError::KeyTooLong`] for a key over [`MAX_KEY_LEN`] bytes,
    /// [`ServiceError::ValidatorTooLong`] for a validator over [`MAX_VALIDATOR_LEN`] bytes,
    /// [`ServiceError::Storage`] for a read failure, or
    /// [`ServiceError::CorruptDocument`] for a stored entity that is not valid: a
    /// document that is not JSON, missing current state, or a tenant-owned row.
    pub async fn batch_get(
        &self,
        _caller: CallerContext<'_>,
        items: &[BatchGetItem],
        selection: FieldSelection,
    ) -> Result<Vec<(EntityKey, EntityLookup)>, ServiceError> {
        // Bounded before any read, as deletion bounds its batch: the ceiling exists
        // to keep one request's work finite, so it cannot be checked after the work.
        if items.is_empty() || items.len() > MAX_BATCH_GET_KEYS {
            return Err(ServiceError::BatchReadOutOfRange { count: items.len() });
        }
        let mut requested: Vec<BatchGetItem> = Vec::with_capacity(items.len());
        let mut seen: std::collections::HashSet<&EntityKey> =
            std::collections::HashSet::with_capacity(items.len());
        for item in items {
            if let EntityKey::GtsId(gts_id) = &item.key
                && gts_id.len() > MAX_KEY_LEN
            {
                return Err(ServiceError::KeyTooLong { len: gts_id.len() });
            }
            if let Some(len) = item
                .if_none_match
                .as_ref()
                .map(IfNoneMatch::longest)
                .filter(|len| *len > MAX_VALIDATOR_LEN)
            {
                return Err(ServiceError::ValidatorTooLong { len });
            }
            if seen.insert(&item.key) {
                requested.push(item.clone());
            }
        }

        let lookup = KeyedLookup::of(requested.iter().map(|item| &item.key));
        if lookup.is_empty() {
            return Ok(requested
                .into_iter()
                .map(|item| (item.key, EntityLookup::NotFound))
                .collect());
        }

        let provider: DBProvider<ServiceError> = DBProvider::new(self.db.clone());
        let scope = Self::scope();
        let stores = Arc::clone(&self.stores);
        // One snapshot keeps each row's atomically written `resource_version`,
        // fingerprint and documents together, so a validator describes the body
        // it is returned with.
        let (answers, rows, current) = provider
            .transaction_with_config(snapshot_read(&self.db), move |tx| {
                Box::pin(async move {
                    let mut rows = lookup.rows(&*stores, tx, &scope).await?;
                    // Before any validator is matched: an unchanged answer discloses too.
                    p0_global_only(&rows)?;

                    let etags = validators(&*stores, tx, &scope, &rows).await?;
                    let answers = answer(requested, &rows, &etags);
                    let found: std::collections::BTreeSet<i64> = answers
                        .iter()
                        .filter_map(|(_, answer)| match answer {
                            Answer::Found(id, _) => Some(*id),
                            Answer::Unchanged(_) | Answer::NotFound => None,
                        })
                        .collect();
                    rows.retain(|row| found.contains(&row.id));
                    // Branch on row kind, not on key: Type Schemas have a document
                    // and D3's three artifacts, Instances only an authored value.
                    let current = read_current(&*stores, tx, &scope, &rows, selection).await?;
                    Ok((answers, rows, current))
                })
            })
            .await?;

        let mut records = build_records(rows, current, selection).await?;
        // Moved out on a row's last mention; cloned only for a row asked by both spellings.
        let mut uses: BTreeMap<i64, usize> = BTreeMap::new();
        for (_, answer) in &answers {
            if let Answer::Found(id, _) = answer {
                *uses.entry(*id).or_default() += 1;
            }
        }
        Ok(answers
            .into_iter()
            .map(|(key, answer)| {
                let lookup = match answer {
                    Answer::NotFound => EntityLookup::NotFound,
                    Answer::Unchanged(etag) => EntityLookup::Unchanged { etag },
                    Answer::Found(id, etag) => {
                        let record = uses.get_mut(&id).and_then(|left| {
                            *left -= 1;
                            if *left == 0 {
                                records.remove(&id)
                            } else {
                                records.get(&id).cloned()
                            }
                        });
                        record.map_or(EntityLookup::NotFound, |record| EntityLookup::Found {
                            record,
                            etag,
                        })
                    }
                };
                (key, lookup)
            })
            .collect())
    }

    /// Resolve each distinct key to an active or deleted entity's pair, or `None`
    /// (DESIGN §3.3). Use [`Self::batch_get`]'s bounds and key rules. Both keyed
    /// identity reads share one snapshot so the two spellings agree.
    ///
    /// # Errors
    /// [`ServiceError::BatchReadOutOfRange`] for an empty or oversized batch,
    /// [`ServiceError::KeyTooLong`] above [`MAX_KEY_LEN`],
    /// [`ServiceError::Storage`] for a read failure, or
    /// [`ServiceError::CorruptDocument`] if a key reaches a tenant-owned row.
    pub async fn batch_resolve(
        &self,
        _caller: CallerContext<'_>,
        keys: &[EntityKey],
    ) -> Result<Vec<(EntityKey, Option<EntityIdentity>)>, ServiceError> {
        // Bounded on the raw count, duplicates included, before any read.
        if keys.is_empty() || keys.len() > MAX_BATCH_GET_KEYS {
            return Err(ServiceError::BatchReadOutOfRange { count: keys.len() });
        }
        let mut requested: Vec<EntityKey> = Vec::with_capacity(keys.len());
        let mut seen: std::collections::HashSet<&EntityKey> =
            std::collections::HashSet::with_capacity(keys.len());
        for key in keys {
            if let EntityKey::GtsId(gts_id) = key
                && gts_id.len() > MAX_KEY_LEN
            {
                return Err(ServiceError::KeyTooLong { len: gts_id.len() });
            }
            if seen.insert(key) {
                requested.push(key.clone());
            }
        }

        let lookup = KeyedLookup::of(requested.iter());
        let rows = if lookup.is_empty() {
            Vec::new()
        } else {
            let provider: DBProvider<ServiceError> = DBProvider::new(self.db.clone());
            let scope = Self::scope();
            let stores = Arc::clone(&self.stores);
            provider
                .transaction_with_config(snapshot_read(&self.db), move |tx| {
                    Box::pin(async move {
                        let rows = lookup.rows(&*stores, tx, &scope).await?;
                        p0_global_only(&rows)?;
                        Ok(rows)
                    })
                })
                .await?
        };

        let rows = RowsByKey::new(&rows);
        Ok(requested
            .into_iter()
            .map(|key| {
                let identity = rows.get(&key).map(|row| EntityIdentity {
                    gts_id: row.gts_id.clone(),
                    gts_uuid: row.gts_uuid,
                });
                (key, identity)
            })
            .collect())
    }

    /// One bounded page of entities in `query.lifecycle`, ordered by canonical identifier and
    /// projected by `query.selection` (D12).
    ///
    /// The page size and its ceiling are deployment configuration, which is why the
    /// default and the refusal live here rather than in a transport adapter: a gRPC
    /// adapter must not be able to page differently from REST.
    ///
    /// # Errors
    /// [`ServiceError::PageSizeOutOfRange`] for a refused `limit`,
    /// [`ServiceError::InvalidPattern`] for a pattern `gts-rust` will not compile,
    /// [`ServiceError::Storage`] for a read failure, or
    /// [`ServiceError::CorruptDocument`] for a stored entity that is not valid.
    pub async fn discover(
        &self,
        _caller: CallerContext<'_>,
        query: &DiscoveryQuery,
    ) -> Result<DiscoveryPage, ServiceError> {
        let max = self.config.limits.page_size_max;
        let limit = match query.limit {
            None => self.config.limits.page_size_default,
            Some(asked) => u32::try_from(asked)
                .ok()
                .filter(|limit| (1..=max).contains(limit))
                .ok_or(ServiceError::PageSizeOutOfRange { limit: asked, max })?,
        };
        // Parsed by `gts-rust`, the sole authority on the pattern grammar
        // (`constraint-gts-implementation`). A string it refuses is a refused
        // request, not an empty page: the two are indistinguishable to a caller
        // that mistyped a wildcard.
        let pattern = query
            .pattern
            .as_deref()
            .map(|raw| {
                GtsIdPattern::try_new(raw).map_err(|e| ServiceError::InvalidPattern {
                    message: e.to_string(),
                })
            })
            .transpose()?;
        let filter = ListFilter {
            pattern,
            kind: query.kind,
            lifecycle: query.lifecycle,
            max_chain_depth: query.max_chain_depth,
        };
        let request = PageRequest {
            after: query.after.clone(),
            limit,
        };

        let provider: DBProvider<ServiceError> = DBProvider::new(self.db.clone());
        let scope = Self::scope();
        let stores = Arc::clone(&self.stores);
        let selection = query.selection;
        let (page, current) = provider
            .transaction_with_config(snapshot_read(&self.db), move |tx| {
                Box::pin(async move {
                    let page = stores.list_page(tx, &scope, &filter, request).await?;
                    // The lookahead row decides the cursor, so it is checked too.
                    p0_global_only(&page.items)?;
                    p0_global_only(page.lookahead.as_slice())?;
                    let current =
                        read_current(&*stores, tx, &scope, &page.items, selection).await?;
                    Ok((page, current))
                })
            })
            .await?;

        let order: Vec<i64> = page.items.iter().map(|row| row.id).collect();
        let mut records = build_records(page.items, current, selection).await?;
        Ok(DiscoveryPage {
            items: order.iter().filter_map(|id| records.remove(id)).collect(),
            limit,
            next_after: page.next_after,
        })
    }
}

pub(crate) fn is_canonical(gts_id: &str) -> bool {
    GtsId::try_new(gts_id).is_ok_and(|id| id.id() == gts_id)
}

/// Group distinct keys by form for identity lookup. Skip non-canonical
/// identifiers that cannot be stored.
struct KeyedLookup {
    gts_ids: Vec<String>,
    gts_uuids: Vec<Uuid>,
}

impl KeyedLookup {
    fn of<'a>(keys: impl Iterator<Item = &'a EntityKey>) -> Self {
        let mut lookup = Self {
            gts_ids: Vec::new(),
            gts_uuids: Vec::new(),
        };
        for key in keys {
            match key {
                EntityKey::GtsId(gts_id) if is_canonical(gts_id) => {
                    lookup.gts_ids.push(gts_id.clone());
                }
                EntityKey::GtsId(_) => {}
                EntityKey::Uuid(gts_uuid) => lookup.gts_uuids.push(*gts_uuid),
            }
        }
        lookup
    }

    /// Nothing that could be stored is asked: every key is absent without a read.
    fn is_empty(&self) -> bool {
        self.gts_ids.is_empty() && self.gts_uuids.is_empty()
    }

    /// The rows the keys name, each once, by entity id.
    async fn rows(
        &self,
        stores: &dyn Stores,
        tx: &toolkit_db::DbTx<'_>,
        scope: &AccessScope,
    ) -> Result<Vec<EntityRow>, ServiceError> {
        let mut rows = stores.find_by_gts_ids(tx, scope, &self.gts_ids).await?;
        rows.extend(stores.find_by_gts_uuids(tx, scope, &self.gts_uuids).await?);
        // Deduplicate rows named by both key forms before further reads.
        rows.sort_by_key(|row| row.id);
        rows.dedup_by_key(|row| row.id);
        Ok(rows)
    }
}

/// Rows found by the key that names them, by either spelling.
struct RowsByKey<'a> {
    by_gts_id: BTreeMap<&'a str, &'a EntityRow>,
    by_gts_uuid: BTreeMap<Uuid, &'a EntityRow>,
}

impl<'a> RowsByKey<'a> {
    fn new(rows: &'a [EntityRow]) -> Self {
        Self {
            by_gts_id: rows.iter().map(|row| (row.gts_id.as_str(), row)).collect(),
            by_gts_uuid: rows.iter().map(|row| (row.gts_uuid, row)).collect(),
        }
    }

    fn get(&self, key: &EntityKey) -> Option<&'a EntityRow> {
        match key {
            EntityKey::GtsId(gts_id) => self.by_gts_id.get(gts_id.as_str()).copied(),
            EntityKey::Uuid(gts_uuid) => self.by_gts_uuid.get(gts_uuid).copied(),
        }
    }
}

/// The entity ids of one kind, for the kind-specific current-state reads.
fn ids_of(rows: &[EntityRow], kind: EntityKind) -> Vec<i64> {
    rows.iter()
        .filter(|row| row.entity_kind == kind)
        .map(|row| row.id)
        .collect()
}

/// Each row's validator. Type Schema fingerprints come from one keyed read.
async fn validators(
    stores: &dyn Stores,
    tx: &toolkit_db::DbTx<'_>,
    scope: &AccessScope,
    rows: &[EntityRow],
) -> Result<BTreeMap<i64, Validator>, ServiceError> {
    let type_ids = ids_of(rows, EntityKind::TypeSchema);
    let fingerprints: BTreeMap<i64, Vec<u8>> = stores
        .current_schema_projections(tx, scope, &type_ids)
        .await?
        .into_iter()
        .map(|projection| (projection.entity_id, projection.cas.resolution_fingerprint))
        .collect();
    rows.iter()
        .map(|row| {
            let fingerprint = match row.entity_kind {
                EntityKind::Instance => None,
                EntityKind::TypeSchema => Some(
                    fingerprints
                        .get(&row.id)
                        .ok_or_else(|| missing_state(&row.gts_id, "current Type Schema state"))?
                        .as_slice(),
                ),
            };
            let etag = Validator::compute(row.resource_version, fingerprint);
            Ok((row.id, etag))
        })
        .collect()
}

/// Match each requested key to its row and the caller's condition to its validator.
fn answer(
    requested: Vec<BatchGetItem>,
    rows: &[EntityRow],
    etags: &BTreeMap<i64, Validator>,
) -> Vec<(EntityKey, Answer)> {
    let rows = RowsByKey::new(rows);
    requested
        .into_iter()
        .map(|item| {
            let id = rows.get(&item.key).map(|row| row.id);
            let answer = match id.and_then(|id| Some((id, *etags.get(&id)?))) {
                None => Answer::NotFound,
                Some((_, etag)) if item.if_none_match.as_ref().is_some_and(|c| c.matches(etag)) => {
                    Answer::Unchanged(etag)
                }
                Some((id, etag)) => Answer::Found(id, etag),
            };
            (item.key, answer)
        })
        .collect()
}

/// Branches on row kind, not on key: only a Type Schema has artifacts.
async fn read_current(
    stores: &dyn Stores,
    tx: &toolkit_db::DbTx<'_>,
    scope: &AccessScope,
    rows: &[EntityRow],
    selection: FieldSelection,
) -> Result<BTreeMap<i64, CurrentReadRow>, ServiceError> {
    let type_ids = ids_of(rows, EntityKind::TypeSchema);
    let instance_ids = ids_of(rows, EntityKind::Instance);
    let mut current = stores
        .read_current_schemas(tx, scope, &type_ids, selection)
        .await?;
    current.extend(
        stores
            .read_current_values(tx, scope, &instance_ids, selection)
            .await?,
    );
    Ok(current
        .into_iter()
        .map(|row| (row.entity_id, row))
        .collect())
}

/// [`into_records`], off the executor when documents are selected: validating them
/// still scans every byte of up to a page of 1 MB documents.
async fn build_records(
    rows: Vec<EntityRow>,
    current: BTreeMap<i64, CurrentReadRow>,
    selection: FieldSelection,
) -> Result<BTreeMap<i64, EntityRecord>, ServiceError> {
    if !selection.selects_any_document() {
        return into_records(rows, current, selection);
    }
    tokio::task::spawn_blocking(move || into_records(rows, current, selection))
        .await
        .map_err(ServiceError::Blocking)?
}

/// A missing current state, or a selected column that did not come back, is
/// corruption rather than absence, whatever the selection.
fn into_records(
    rows: Vec<EntityRow>,
    mut current: BTreeMap<i64, CurrentReadRow>,
    selection: FieldSelection,
) -> Result<BTreeMap<i64, EntityRecord>, ServiceError> {
    let mut out = BTreeMap::new();
    for row in rows {
        let state = current.remove(&row.id).ok_or_else(|| {
            let what = match row.entity_kind {
                EntityKind::TypeSchema => "current Type Schema state",
                EntityKind::Instance => "current Instance state",
            };
            missing_state(&row.gts_id, what)
        })?;
        let is_schema = row.entity_kind == EntityKind::TypeSchema;
        let ownership = ownership(&row)?;
        let document = |field: EntityField, text: Option<String>| {
            select_document(selection, field, is_schema, text, &row.gts_id)
        };
        let content = document(EntityField::Content, state.content)?;
        let resolved_schema = document(EntityField::ResolvedSchema, state.resolved_schema)?;
        let effective_traits = document(EntityField::EffectiveTraits, state.effective_traits)?;
        let effective_traits_schema = document(
            EntityField::EffectiveTraitsSchema,
            state.effective_traits_schema,
        )?;
        let provenance = if is_schema && selection.contains(EntityField::Provenance) {
            let skipped = state.compat_forced.ok_or_else(|| {
                missing_state(&row.gts_id, "provenance.compatibility_check_skipped")
            })?;
            Some(Provenance {
                compatibility_check_skipped: skipped,
            })
        } else {
            None
        };
        out.insert(
            row.id,
            EntityRecord {
                gts_id: row.gts_id,
                gts_uuid: row.gts_uuid,
                kind: row.entity_kind,
                origin: selection
                    .contains(EntityField::Origin)
                    .then_some(ManagedOrigin {
                        resource_version: row.resource_version,
                        created_at: row.created_at,
                        updated_at: row.updated_at,
                    }),
                lifecycle_status: row.lifecycle_status,
                ownership,
                content,
                resolved_schema,
                effective_traits,
                effective_traits_schema,
                provenance,
            },
        );
    }
    Ok(out)
}

/// Refuse every read that reaches a tenant-owned row, on either plane, before it
/// answers anything about it.
fn p0_global_only(rows: &[EntityRow]) -> Result<(), ServiceError> {
    rows.iter().try_for_each(|row| ownership(row).map(drop))
}

/// P0 stores no tenant-owned entity, so a read refuses one rather than guess how it
/// relates to the caller. P1's plane-aware filter replaces this: platform reads see
/// global entities only, tenant reads the visibility fence.
fn ownership(row: &EntityRow) -> Result<Ownership, ServiceError> {
    match row.ownership_scope {
        OwnershipScope::Global => Ok(Ownership::Global),
        OwnershipScope::Tenant => Err(ServiceError::CorruptDocument(format!(
            "entity '{}' is tenant-owned, which P0 never stores",
            row.gts_id
        ))),
    }
}

fn select_document(
    selection: FieldSelection,
    field: EntityField,
    is_schema: bool,
    text: Option<String>,
    gts_id: &str,
) -> Result<Option<Box<RawValue>>, ServiceError> {
    let applicable = field == EntityField::Content || is_schema;
    if !selection.contains(field) || !applicable {
        return Ok(None);
    }
    let text = text.ok_or_else(|| missing_state(gts_id, field.name()))?;
    raw_stored(text, gts_id).map(Some)
}

fn missing_state(gts_id: &str, what: &str) -> ServiceError {
    ServiceError::CorruptDocument(format!("entity '{gts_id}' has no {what}"))
}

/// Validated, not trusted: a `RawValue` is written to the response verbatim, so
/// text that is not JSON must fail here rather than corrupt the body.
fn raw_stored(text: String, gts_id: &str) -> Result<Box<RawValue>, ServiceError> {
    RawValue::from_string(text)
        .map_err(|e| ServiceError::CorruptDocument(format!("'{gts_id}' stored non-JSON text: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::enums::OwnershipScope;

    /// P0 stores no tenant-owned entity: a read refuses one rather than disclose it
    /// with a guessed relation to the caller.
    #[test]
    fn a_read_refuses_a_tenant_owned_row() {
        let row = |ownership_scope, owner_tenant_id| EntityRow {
            id: 1,
            gts_uuid: Uuid::nil(),
            gts_id: toolkit_gts::gts_id!("cf.core.example.type.v1~").to_owned(),
            entity_kind: EntityKind::TypeSchema,
            family_id: 1,
            ownership_scope,
            owner_tenant_id,
            owning_gear: None,
            lifecycle_status: LifecycleStatus::Active,
            resource_version: 1,
            deleted_at: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        };
        assert_eq!(
            ownership(&row(OwnershipScope::Global, None)).ok(),
            Some(Ownership::Global)
        );
        let refused = ownership(&row(OwnershipScope::Tenant, Some(Uuid::from_u128(7))))
            .expect_err("P0 refuses a tenant-owned row");
        assert!(matches!(refused, ServiceError::CorruptDocument(_)));
        assert_eq!(
            refused.to_string(),
            format!(
                "a stored entity is invalid: entity '{}' is tenant-owned, which P0 never stores",
                toolkit_gts::gts_id!("cf.core.example.type.v1~")
            )
        );
    }

    const AT: OffsetDateTime = time::macros::datetime!(2026-09-23 10:00:00 UTC);

    fn row(kind: EntityKind) -> EntityRow {
        EntityRow {
            id: 7,
            gts_uuid: Uuid::nil(),
            gts_id: toolkit_gts::gts_id!("cf.core.example.type.v1~").to_owned(),
            entity_kind: kind,
            family_id: 1,
            ownership_scope: OwnershipScope::Global,
            owner_tenant_id: None,
            owning_gear: Some("types-registry".to_owned()),
            lifecycle_status: LifecycleStatus::Active,
            resource_version: 1,
            deleted_at: None,
            created_at: AT,
            updated_at: AT,
        }
    }

    fn state(content: Option<&str>) -> BTreeMap<i64, CurrentReadRow> {
        BTreeMap::from([(
            7,
            CurrentReadRow {
                entity_id: 7,
                content: content.map(str::to_owned),
                resolved_schema: None,
                effective_traits: None,
                effective_traits_schema: None,
                compat_forced: None,
            },
        )])
    }

    fn content() -> FieldSelection {
        FieldSelection::parse(&["content"]).expect("valid")
    }

    #[test]
    fn a_selected_document_that_did_not_come_back_is_corruption_not_absence() {
        let result = into_records(vec![row(EntityKind::TypeSchema)], state(None), content());
        assert!(
            matches!(result, Err(ServiceError::CorruptDocument(ref d)) if d.contains("content")),
            "{result:?}",
        );
    }

    #[test]
    fn an_unselected_document_is_neither_read_nor_parsed() {
        let records = into_records(
            vec![row(EntityKind::TypeSchema)],
            state(Some("not json")),
            FieldSelection::default(),
        )
        .expect("an unselected column is never parsed");
        assert!(records[&7].content.is_none());
    }

    #[test]
    fn a_selected_json_null_is_kept_as_a_value() {
        let records = into_records(
            vec![row(EntityKind::Instance)],
            state(Some("null")),
            content(),
        )
        .expect("valid");
        assert_eq!(
            records[&7].content.as_deref().map(RawValue::get),
            Some("null")
        );
    }

    #[test]
    fn a_selected_document_that_is_not_json_is_corruption() {
        let result = into_records(
            vec![row(EntityKind::Instance)],
            state(Some("not json")),
            content(),
        );
        assert!(
            matches!(result, Err(ServiceError::CorruptDocument(ref d)) if d.contains(&format!("{}cf.core", toolkit_gts::GTS_ID_PREFIX))),
            "{result:?}",
        );
    }

    #[tokio::test]
    async fn a_failed_blocking_task_keeps_its_panic_classification() {
        let panicked = tokio::spawn(async {
            std::panic::resume_unwind(Box::new("injected record construction panic"));
        })
        .await
        .expect_err("the task panicked");
        let error = ServiceError::Blocking(panicked);
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<tokio::task::JoinError>());
        assert!(
            source.is_some_and(tokio::task::JoinError::is_panic),
            "{error:?}"
        );
    }

    fn provenance() -> FieldSelection {
        FieldSelection::parse(&["provenance"]).expect("valid")
    }

    #[test]
    fn a_selected_schema_provenance_that_did_not_come_back_is_corruption() {
        let result = into_records(vec![row(EntityKind::TypeSchema)], state(None), provenance());
        assert!(
            matches!(result, Err(ServiceError::CorruptDocument(ref d)) if d.contains("compatibility_check_skipped")),
            "{result:?}"
        );
    }

    #[test]
    fn selected_schema_provenance_keeps_its_stored_value_false_included() {
        for stored in [true, false] {
            let mut current = state(None);
            current.get_mut(&7).expect("row").compat_forced = Some(stored);
            let records = into_records(vec![row(EntityKind::TypeSchema)], current, provenance())
                .expect("valid");
            assert_eq!(
                records[&7].provenance,
                Some(Provenance {
                    compatibility_check_skipped: stored
                })
            );
        }
    }

    #[test]
    fn an_instance_has_no_provenance_even_when_it_is_selected() {
        let records = into_records(vec![row(EntityKind::Instance)], state(None), provenance())
            .expect("an Instance has no provenance to read");
        assert_eq!(records[&7].provenance, None);
    }

    #[test]
    fn unselected_schema_provenance_is_absent() {
        let mut current = state(None);
        current.get_mut(&7).expect("row").compat_forced = Some(true);
        let records = into_records(
            vec![row(EntityKind::TypeSchema)],
            current,
            FieldSelection::default(),
        )
        .expect("valid");
        assert_eq!(records[&7].provenance, None);
    }
}

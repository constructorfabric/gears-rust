#![allow(clippy::unwrap_used, clippy::expect_used, dead_code, unused_imports)]

//! Common test utilities for types-registry integration tests.
//!
//! Each test binary uses a subset of these helpers, hence the lint allowances.

pub mod platform_server;
mod test_stores;

use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use test_stores::{FailingCall, Hooks, PausePoint, SharedPause, TestStores, TestStoresBuilder};

use gts::GtsConfig;
use types_registry::{
    config::TypesRegistryConfig, domain::registry_service::EntityLookup,
    domain::service::TypesRegistryService, infra::InMemoryGtsRepository,
};

pub fn default_config() -> GtsConfig {
    TypesRegistryConfig::default().to_gts_config()
}

pub fn create_service() -> Arc<TypesRegistryService> {
    let repo = Arc::new(InMemoryGtsRepository::new(default_config()));
    Arc::new(TypesRegistryService::new(
        repo,
        TypesRegistryConfig::default(),
    ))
}

/// Per-test temporary directory removed during unwinding as well as on success.
///
/// Declaring the guard before a database provider makes Rust drop the provider
/// first, so `SQLite` has released the file by the time this cleanup runs.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create test temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            eprintln!(
                "failed to clean up test directory {}: {error}",
                self.path.display()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Database harness
// ---------------------------------------------------------------------------

use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::AccessScope;
use toolkit_db::{ConnectOpts, DbError, connect_db, legacy::DBProvider};

/// In-memory `SQLite` with the managed-state migration applied.
///
/// `max_conns = 1`: a bare `sqlite::memory:` gives every pooled connection its
/// own empty database, so a second connection would see no tables at all.
pub async fn test_db() -> Arc<DBProvider<DbError>> {
    provider_for("sqlite::memory:", 1).await
}

/// File-backed `SQLite` with a real pool, for the tests that need more than one
/// connection against the same database. The caller owns the temporary
/// directory and drops it to clean up.
pub async fn test_db_file(path: &std::path::Path) -> Arc<DBProvider<DbError>> {
    let dsn = format!(
        "{}?mode=rwc",
        toolkit_db::sqlite_file_dsn(path).expect("SQLite test path is UTF-8")
    );
    provider_for(&dsn, 4).await
}

/// File-backed `SQLite` in WAL mode, allowing writers to commit during an open
/// read snapshot. Matches the interleaving tested under PostgreSQL/MySQL
/// `REPEATABLE READ`; rollback journaling would block the writer.
pub async fn test_db_file_wal(path: &std::path::Path) -> Arc<DBProvider<DbError>> {
    let dsn = format!(
        "{}?mode=rwc&journal_mode=wal",
        toolkit_db::sqlite_file_dsn(path).expect("SQLite test path is UTF-8")
    );
    provider_for(&dsn, 4).await
}

/// Any DSN with the managed-state migration applied. The `integration` suite
/// hands this a container DSN so the `PostgreSQL` and `MySQL` repository tests
/// exercise the same code path as the `SQLite` ones.
pub async fn provider_for(dsn: &str, max_conns: u32) -> Arc<DBProvider<DbError>> {
    let opts = ConnectOpts {
        max_conns: Some(max_conns),
        min_conns: Some(1),
        ..Default::default()
    };
    let dsn_scheme = dsn.split(':').next().unwrap_or("database");
    let db = connect_db(dsn, opts)
        .await
        .unwrap_or_else(|e| panic!("connect {dsn_scheme} test database: {e}"));
    run_migrations_for_testing(&db, migrations())
        .await
        .expect("run migrations");
    Arc::new(DBProvider::new(db))
}

fn migrations() -> Vec<Box<dyn sea_orm_migration::MigrationTrait>> {
    use sea_orm_migration::MigratorTrait;
    types_registry::infra::storage::Migrator::migrations()
}

pub async fn test_db_with_outbox() -> Arc<DBProvider<DbError>> {
    let name = format!("tr-outbox-{}", uuid::Uuid::new_v4());
    provider_for_with_outbox(&format!("sqlite:file:{name}?mode=memory&cache=shared"), 4).await
}

pub async fn provider_for_with_outbox(dsn: &str, max_conns: u32) -> Arc<DBProvider<DbError>> {
    let opts = ConnectOpts {
        max_conns: Some(max_conns),
        min_conns: Some(1),
        ..Default::default()
    };
    let dsn_scheme = dsn.split(':').next().unwrap_or("database");
    let db = connect_db(dsn, opts)
        .await
        .unwrap_or_else(|e| panic!("connect {dsn_scheme} test database: {e}"));
    let mut all = migrations();
    all.extend(
        toolkit_db::outbox::outbox_migrations_with_prefix(
            types_registry::infra::outbox::TABLE_PREFIX,
        )
        .expect("outbox migration prefix"),
    );
    run_migrations_for_testing(&db, all)
        .await
        .expect("run migrations");
    Arc::new(DBProvider::new(db))
}

pub async fn await_delivery<T, F, Fut>(what: &str, read: F) -> T
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    use std::time::Duration;

    // Generous on purpose: coverage-instrumented builds under full test
    // parallelism deliver slower, and the wait ends as soon as the value arrives.
    const DEADLINE: Duration = Duration::from_secs(10);
    const FIRST_BACKOFF: Duration = Duration::from_millis(10);
    const MAX_BACKOFF: Duration = Duration::from_millis(100);

    let deadline = tokio::time::Instant::now() + DEADLINE;
    let mut backoff = FIRST_BACKOFF;
    loop {
        if let Some(value) = read().await {
            return value;
        }
        assert!(
            tokio::time::Instant::now() + backoff < deadline,
            "{what}: the outbox did not deliver within {DEADLINE:?}"
        );
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// The database-backed persistence ports, as the gear wires them. Tests that
/// drive `accept` / `run_operation` / `RegistryService` pass this: the domain names
/// only its ports, so the adapter is chosen here exactly as `init()` chooses it.
/// A read document as a tree, to compare with an authored `json!` value.
pub fn doc(raw: Option<&serde_json::value::RawValue>) -> Option<serde_json::Value> {
    raw.map(|raw| serde_json::from_str(raw.get()).expect("a read document is JSON"))
}

/// A batch read's answer for `key`, found by key: batch order is not contractual
/// (DESIGN §3.3).
pub fn answer_for<'a>(
    results: &'a [(EntityKey, EntityLookup)],
    key: &EntityKey,
) -> &'a EntityLookup {
    &results
        .iter()
        .find(|(asked, _)| asked == key)
        // Neither the key nor the results are printed: both can carry a `Uuid`,
        // and CodeQL reads a `{:?}` of one as cleartext logging.
        .expect("every asked key is answered")
        .1
}

pub fn stores() -> Arc<dyn types_registry::domain::ports::Stores> {
    Arc::new(types_registry::infra::storage::Repos)
}

/// The scope every P0 read and write runs under. P0 has no PDP (ceiling C6) and
/// the entities are `#[secure(unrestricted)]`, so `allow_all` is the honest
/// value: a legitimate authorization outcome with no row-level filtering, not a
/// bypass. `AccessScope::default()` is deny-all, which is what an unset scope
/// would give.
pub fn allow_all() -> AccessScope {
    AccessScope::allow_all()
}

#[must_use]
/// The caller a test's direct service call is made for: a platform workload, as the local
/// platform client passes it. P0 reads it nowhere (C2/C6).
#[allow(
    dead_code,
    reason = "not every integration test crate that compiles common uses the shared caller"
)]
pub fn caller() -> types_registry::domain::caller::CallerContext<'static> {
    static CONTEXT: std::sync::LazyLock<toolkit_security::PlatformSecurityContext> =
        std::sync::LazyLock::new(toolkit_security::PlatformSecurityContext::outbound_marker);
    types_registry::domain::caller::CallerContext::Platform(&CONTEXT)
}

pub fn metrics() -> std::sync::Arc<dyn types_registry::domain::ports::metrics::AdmissionMetrics> {
    std::sync::Arc::new(types_registry::domain::ports::metrics::NoopMetrics)
}

/// In-memory `tracing` capture for a binary's one global subscriber: a
/// per-future subscriber is not isolated from concurrent tests.
#[derive(Clone, Default)]
pub struct CapturedLog(Arc<parking_lot::Mutex<Vec<u8>>>);

impl CapturedLog {
    /// Install as the process-wide subscriber. Call once per test binary.
    pub fn install_global() -> Self {
        let captured = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(captured.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("this binary installs exactly one subscriber");
        captured
    }

    pub fn clear(&self) {
        self.0.lock().clear();
    }

    /// Whether `needle` appears anywhere: a leak outside the operation's span
    /// is still a leak.
    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        String::from_utf8_lossy(&self.0.lock()).contains(needle)
    }

    /// Only the lines naming `operation_id`, so a concurrent test cannot
    /// satisfy or break an assertion.
    #[must_use]
    pub fn lines_for(&self, operation_id: uuid::Uuid) -> String {
        let needle = operation_id.to_string();
        String::from_utf8_lossy(&self.0.lock())
            .lines()
            .filter(|line| line.contains(&needle))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLog {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

/// Enqueues nothing, for tests that drive `admit` themselves. Test-only: a
/// production composition must never commit an operation with no message.
#[derive(Debug, Default)]
pub struct NoDispatch;

#[async_trait::async_trait]
impl types_registry::domain::admission::OperationDispatch for NoDispatch {
    async fn enqueue(
        &self,
        _tx: &toolkit_db::DbTx<'_>,
        _operation_id: uuid::Uuid,
    ) -> Result<toolkit_db::outbox::Wake, types_registry::domain::admission::OutboxError> {
        Ok(toolkit_db::outbox::Wake::empty())
    }
}

#[must_use]
pub fn no_dispatch() -> Arc<dyn types_registry::domain::admission::OperationDispatch> {
    Arc::new(NoDispatch)
}

#[derive(Debug, Default)]
pub struct RecordingDeliveryMetrics {
    outcomes: parking_lot::Mutex<Vec<types_registry::domain::ports::metrics::DeliveryOutcome>>,
}

impl RecordingDeliveryMetrics {
    #[must_use]
    pub fn outcomes(&self) -> Vec<types_registry::domain::ports::metrics::DeliveryOutcome> {
        self.outcomes.lock().clone()
    }
}

impl types_registry::domain::ports::metrics::AdmissionMetrics for RecordingDeliveryMetrics {
    fn unchanged_probe(&self, _hit: bool) {}

    fn candidate_terminalized(
        &self,
        _status: types_registry::domain::ports::metrics::TerminalStatus,
        _labels: types_registry::domain::ports::metrics::PassLabels,
    ) {
    }

    fn refused(
        &self,
        _stage: types_registry::domain::ports::metrics::RefusalStage,
        _reason: &'static str,
        _labels: types_registry::domain::ports::metrics::PassLabels,
    ) {
    }

    fn compat_verdict(
        &self,
        _verdict: gts::CompatibilityVerdict,
        _forced: bool,
        _labels: types_registry::domain::ports::metrics::PassLabels,
    ) {
    }

    fn revalidation_retried(
        &self,
        _drift: &types_registry::domain::admission::vector::VectorDrift,
    ) {
    }

    fn observe_activation_write_set(
        &self,
        _refreshed: usize,
        _labels: types_registry::domain::ports::metrics::PassLabels,
    ) {
    }

    fn observe_operation_duration(&self, _elapsed: std::time::Duration) {}

    fn admission_delivery(&self, outcome: types_registry::domain::ports::metrics::DeliveryOutcome) {
        self.outcomes.lock().push(outcome);
    }
}

pub fn limits() -> types_registry::config::Limits {
    types_registry::config::Limits::default()
}

pub fn worker_settings() -> types_registry::config::WorkerSettings {
    types_registry::config::WorkerSettings::default()
}

// ---------------------------------------------------------------------------
// Managed-state fixtures
// ---------------------------------------------------------------------------
//
// `type_schema` and `type_schema_revision` have no repository writer: those writes
// belong to the admission worker, their first caller. Tests that need admitted rows
// write them through their `ActiveModel`s and share the operation → item → revision
// → current-pointer boilerplate here.

use sea_orm::ActiveValue::Set;
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, secure_insert};
use types_registry::infra::storage::entity::enums::{
    OperationItemStatus, OperationKind, OperationStatus, Plane,
};
use types_registry::infra::storage::entity::{
    operation, operation_item, type_schema, type_schema_revision,
};
use uuid::Uuid;

/// A completed registration operation and its single item, which every revision
/// row needs: `type_schema_revision.operation_item_id` is a `RESTRICT` foreign
/// key pinning the admitting provenance. Returns the item id.
pub async fn seed_operation_item(
    runner: &impl DBRunner,
    gts_id: &str,
    revision_no: i32,
    now: OffsetDateTime,
) -> i64 {
    seed_completed_operation_item(runner, gts_id, revision_no, now)
        .await
        .1
}

/// [`seed_operation_item`], also handing back the operation id — for a test that
/// drives the worker over the seeded operation rather than only over its item.
pub async fn seed_completed_operation_item(
    runner: &impl DBRunner,
    gts_id: &str,
    revision_no: i32,
    now: OffsetDateTime,
) -> (Uuid, i64) {
    let scope = allow_all();
    let op_id = Uuid::new_v4();
    secure_insert::<operation::Entity>(
        operation::ActiveModel {
            id: Set(op_id),
            kind: Set(OperationKind::Registration),
            dry_run: Set(false),
            plane: Set(Plane::Platform),
            tenant_id: Set(None),
            principal_id: Set(Uuid::from_u128(0xB1)),
            idempotency_key: Set(format!("idem-{op_id}")),
            // 32 bytes, as the columns are declared: a shorter value stores fine
            // but fails on the way back out, which only shows up once a test reads
            // the operation row rather than only its item.
            idempotency_scope_hash: Set(vec![0x01; 32]),
            request_fingerprint: Set(vec![0x02; 32]),
            status: Set(OperationStatus::Completed),
            created_at: Set(now),
            started_at: Set(Some(now)),
            completed_at: Set(Some(now)),
        },
        &scope,
        runner,
    )
    .await
    .expect("insert operation");

    let item = secure_insert::<operation_item::Entity>(
        operation_item::ActiveModel {
            operation_id: Set(op_id),
            item_no: Set(0),
            entity_key: Set(gts_id.to_owned()),
            dry_run: Set(false),
            kind: Set(OperationKind::Registration),
            expected_resource_version: Set(0),
            status: Set(OperationItemStatus::Succeeded),
            request_payload: Set(None),
            result_revision_no: Set(Some(revision_no)),
            result_resource_version: Set(Some(i64::from(revision_no))),
            error_payload: Set(None),
            created_at: Set(now),
            started_at: Set(Some(now)),
            completed_at: Set(Some(now)),
            ..Default::default()
        },
        &scope,
        runner,
    )
    .await
    .expect("insert operation item");
    (op_id, item.id)
}

/// A **pending** item naming a positive `expected_resource_version`: the input a
/// revision commit terminalizes, and the only shape `mark_item_unchanged` accepts
/// (`ck_tr_operation_item_state` requires `expected_resource_version >= 1` for
/// `unchanged`). Returns the item id.
pub async fn seed_pending_revision_item(
    runner: &impl DBRunner,
    gts_id: &str,
    expected_resource_version: i64,
    now: OffsetDateTime,
) -> i64 {
    seed_pending_revision_item_with(runner, gts_id, expected_resource_version, "{}", false, now)
        .await
        .1
}

/// Seed an item with a chosen payload and stored waiver. Direct writes allow
/// non-waivable baselines that acceptance would reject, testing worker re-authorization.
pub async fn seed_pending_revision_item_with(
    runner: &impl DBRunner,
    gts_id: &str,
    expected_resource_version: i64,
    request_payload: &str,
    compat_forced: bool,
    now: OffsetDateTime,
) -> (Uuid, i64) {
    let scope = allow_all();
    let op_id = Uuid::new_v4();
    secure_insert::<operation::Entity>(
        operation::ActiveModel {
            id: Set(op_id),
            kind: Set(OperationKind::Registration),
            dry_run: Set(false),
            plane: Set(Plane::Platform),
            tenant_id: Set(None),
            principal_id: Set(Uuid::from_u128(0xB1)),
            idempotency_key: Set(format!("idem-{op_id}")),
            // `read_operation` requires both digests to be 32 bytes.
            idempotency_scope_hash: Set(vec![0x01; 32]),
            request_fingerprint: Set(vec![0x02; 32]),
            status: Set(OperationStatus::Running),
            created_at: Set(now),
            started_at: Set(Some(now)),
            completed_at: Set(None),
        },
        &scope,
        runner,
    )
    .await
    .expect("insert operation");

    let item = secure_insert::<operation_item::Entity>(
        operation_item::ActiveModel {
            operation_id: Set(op_id),
            item_no: Set(0),
            entity_key: Set(gts_id.to_owned()),
            dry_run: Set(false),
            kind: Set(OperationKind::Registration),
            expected_resource_version: Set(expected_resource_version),
            compat_forced: Set(compat_forced),
            status: Set(OperationItemStatus::Pending),
            request_payload: Set(Some(request_payload.to_owned())),
            result_revision_no: Set(None),
            result_resource_version: Set(None),
            error_payload: Set(None),
            created_at: Set(now),
            started_at: Set(None),
            completed_at: Set(None),
            ..Default::default()
        },
        &scope,
        runner,
    )
    .await
    .expect("insert pending operation item");
    (op_id, item.id)
}

/// A **pending deletion** item written directly, so a test can produce a shape
/// acceptance refuses — a deletion with no `expected_resource_version` being the
/// one the worker still has to answer for. Returns `(operation_id, item_id)`.
pub async fn seed_pending_deletion_item(
    runner: &impl DBRunner,
    gts_id: &str,
    expected_resource_version: i64,
    dry_run: bool,
    now: OffsetDateTime,
) -> (Uuid, i64) {
    let scope = allow_all();
    let op_id = Uuid::new_v4();
    secure_insert::<operation::Entity>(
        operation::ActiveModel {
            id: Set(op_id),
            kind: Set(OperationKind::Deletion),
            dry_run: Set(dry_run),
            plane: Set(Plane::Platform),
            tenant_id: Set(None),
            principal_id: Set(Uuid::from_u128(0xB1)),
            idempotency_key: Set(format!("idem-{op_id}")),
            idempotency_scope_hash: Set(vec![0x01; 32]),
            request_fingerprint: Set(vec![0x02; 32]),
            status: Set(OperationStatus::Running),
            created_at: Set(now),
            started_at: Set(Some(now)),
            completed_at: Set(None),
        },
        &scope,
        runner,
    )
    .await
    .expect("insert operation");

    let item = secure_insert::<operation_item::Entity>(
        operation_item::ActiveModel {
            operation_id: Set(op_id),
            item_no: Set(0),
            entity_key: Set(gts_id.to_owned()),
            dry_run: Set(dry_run),
            kind: Set(OperationKind::Deletion),
            expected_resource_version: Set(expected_resource_version),
            compat_forced: Set(false),
            status: Set(OperationItemStatus::Pending),
            // `ck_tr_operation_item_state` requires a payload while pending, and
            // a deletion records the absence of a document as JSON `null`.
            request_payload: Set(Some("null".to_owned())),
            result_revision_no: Set(None),
            result_resource_version: Set(None),
            error_payload: Set(None),
            created_at: Set(now),
            started_at: Set(None),
            completed_at: Set(None),
            ..Default::default()
        },
        &scope,
        runner,
    )
    .await
    .expect("insert pending deletion item");
    (op_id, item.id)
}

/// One immutable authored revision.
pub async fn seed_type_schema_revision(
    runner: &impl DBRunner,
    entity_id: i64,
    revision_no: i32,
    operation_item_id: i64,
    raw_schema: &str,
    now: OffsetDateTime,
) {
    secure_insert::<type_schema_revision::Entity>(
        type_schema_revision::ActiveModel {
            entity_id: Set(entity_id),
            revision_no: Set(revision_no),
            raw_schema: Set(raw_schema.to_owned()),
            gts_spec_version: Set(gts::GTS_SPECIFICATION_VERSION.to_owned()),
            gts_impl_version: Set(gts::GTS_IMPLEMENTATION_VERSION.to_owned()),
            compat_forced: Set(false),
            operation_item_id: Set(operation_item_id),
            created_at: Set(now),
            updated_at: Set(now),
        },
        &allow_all(),
        runner,
    )
    .await
    .expect("insert type schema revision");
}

/// The current-state row pointing at a revision. The resolved artifacts are
/// placeholders: nothing under test reads them, because the transient store
/// resolves from the *authored* document (D3).
pub async fn seed_current_type_schema(
    runner: &impl DBRunner,
    entity_id: i64,
    revision_no: i32,
    resolved_schema: &str,
    now: OffsetDateTime,
) {
    secure_insert::<type_schema::Entity>(
        type_schema::ActiveModel {
            entity_id: Set(entity_id),
            revision_no: Set(revision_no),
            resolved_schema: Set(resolved_schema.to_owned()),
            effective_traits: Set("{}".to_owned()),
            effective_traits_schema: Set("{}".to_owned()),
            resolution_fingerprint: Set(vec![0x11]),
            created_at: Set(now),
            updated_at: Set(now),
        },
        &allow_all(),
        runner,
    )
    .await
    .expect("insert current type schema");
}

/// Rewrite stored dialects to test baselines from a different admissible set.
/// P0 acceptance permits only Draft-07, so normal submission cannot create them.
pub async fn restate_stored_dialect(db: &Arc<DBProvider<DbError>>, gts_id: &str, dialect: &str) {
    restate_stored_revision(db, gts_id, |document| {
        document["$schema"] = serde_json::json!(dialect);
    })
    .await;
}

/// Graft a dangling `$ref` onto stored revisions to test `baseline_unresolvable`.
/// Normal admission rejects such documents.
pub async fn graft_stored_ref(db: &Arc<DBProvider<DbError>>, gts_id: &str, target: &str) {
    let reference = format!("gts://{target}");
    restate_stored_revision(db, gts_id, |document| {
        document["properties"]["grafted"] = serde_json::json!({ "$ref": reference });
    })
    .await;
}

/// Rewrite every stored revision of `gts_id` through `edit`.
async fn restate_stored_revision(
    db: &Arc<DBProvider<DbError>>,
    gts_id: &str,
    edit: impl Fn(&mut serde_json::Value),
) {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter};
    use toolkit_db::secure::{SecureEntityExt, SecureUpdateExt};

    let scope = allow_all();
    let conn = db.conn().expect("conn");
    let own_id = format!("gts://{gts_id}");
    let rows = type_schema_revision::Entity::find()
        .secure()
        .scope_with(&scope)
        .all(&conn)
        .await
        .expect("stored revisions");
    let mut rewritten = 0;
    for row in rows {
        let mut document: serde_json::Value =
            serde_json::from_str(&row.raw_schema).expect("a stored revision is valid JSON");
        if document["$id"].as_str() != Some(own_id.as_str()) {
            continue;
        }
        edit(&mut document);
        let result = type_schema_revision::Entity::update_many()
            .secure()
            .col_expr(
                type_schema_revision::Column::RawSchema,
                Expr::value(document.to_string()),
            )
            .filter(
                Condition::all()
                    .add(type_schema_revision::Column::EntityId.eq(row.entity_id))
                    .add(type_schema_revision::Column::RevisionNo.eq(row.revision_no)),
            )
            .scope_with(&scope)
            .exec(&conn)
            .await
            .expect("rewrite the stored revision");
        assert_eq!(result.rows_affected, 1);
        rewritten += 1;
    }
    assert!(
        rewritten > 0,
        "no stored revision of '{gts_id}' was found to restate; the fixture would \
         otherwise assert over a baseline it never changed",
    );
}

// ---------------------------------------------------------------------------
// Submitting either kind of operation
// ---------------------------------------------------------------------------

use types_registry::domain::admission::acceptance::{
    AcceptanceContext, AcceptanceError, accept, accept_deletion,
};
use types_registry::domain::admission::{
    Accepted, DeleteRequest, DeleteTarget, OperationDispatch, SubmitRequest,
};
use types_registry::domain::enums::OperationKind as DomainOperationKind;
use types_registry::domain::key::EntityKey;
use types_registry::domain::ports::Stores;

/// A deletion of the entities `request` names, as both REST routes build one.
/// Tests describe a batch as candidates whatever its kind; a deletion target has
/// no document and no `force`, so a candidate carrying either is a test bug.
pub fn deletion_of(request: SubmitRequest) -> DeleteRequest {
    DeleteRequest {
        idempotency_key: request.idempotency_key,
        dry_run: request.dry_run,
        targets: request
            .candidates
            .into_iter()
            .map(|candidate| {
                assert!(
                    candidate.content.is_none() && !candidate.force,
                    "a deletion target carries no document and no force: {}",
                    candidate.gts_id,
                );
                DeleteTarget {
                    key: EntityKey::parse(&candidate.gts_id),
                    expected_resource_version: candidate.expected_resource_version,
                }
            })
            .collect(),
    }
}

/// Accept `request` as the operation `kind` names: a registration as itself, a
/// deletion through [`deletion_of`] and `accept_deletion`.
#[expect(
    clippy::too_many_arguments,
    reason = "`accept`'s own context, plus the kind that picks between it and `accept_deletion`"
)]
pub async fn accept_as(
    kind: DomainOperationKind,
    stores: &Arc<dyn Stores>,
    db: &DBProvider<AcceptanceError>,
    scope: &AccessScope,
    ctx: &AcceptanceContext<'_>,
    dispatch: &Arc<dyn OperationDispatch>,
    request: SubmitRequest,
    now: OffsetDateTime,
) -> Result<Accepted, AcceptanceError> {
    match kind {
        DomainOperationKind::Registration => {
            accept(stores, db, scope, ctx, dispatch, &request, now).await
        }
        DomainOperationKind::Deletion => {
            accept_deletion(stores, db, scope, ctx, dispatch, &deletion_of(request), now).await
        }
    }
}

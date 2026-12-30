//! Fakes and fixtures shared by this crate's unit tests.
//!
//! Every fake here stands in for a port the gear resolves from the platform at
//! init — the types registry, the audit sink, the tenant resolver — so a test
//! can run the real domain code and the real repositories over an in-memory
//! database without a platform around it.

pub mod activation_repo_forward;
pub mod event_broker_stubs;
pub mod scripted_broker;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::data::{
    AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use sea_orm_migration::MigratorTrait;
use serde_json::Value;
use settings_service_sdk::SettingKey;
use toolkit::client_hub::ClientHub;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::test_support::QueryRecorder;
use toolkit_db::{ConnectOpts, Db, DbError, connect_db, legacy::DBProvider};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use crate::audit::{AuditRecord, AuditSink};
use crate::domain::contribution::SettingTypeRegistrar;
use crate::domain::error::DomainError;
use crate::domain::metric_labels::{
    AuditKind, AuthzReason, ChangeType, DeclarationSource, LookupResult, Operation, Outcome,
    ReadSource, ResolveFailure, RetentionResult, ScopeClass, ScopeKind, SecretUseResult,
    StepUpResult,
};
use crate::domain::platform_scope::PlatformScope;
use crate::domain::ports::StepUpOperation;
use crate::domain::resolution::{Subtree, TenantHierarchy};
use crate::domain::validation::TypeReader;
use crate::infra::registry_types::RegistryTypes;
use crate::infra::type_validator::{RegisteredType, SchemaSource};

use std::num::NonZeroU32;
use std::time::Duration;

use secrecy::SecretString;
use serde_json::json;
use toolkit_security::{AccessScope, SecurityContext};

use crate::domain::category::{CategoryDraft, CategoryKey, CategoryRepository};
use crate::domain::declaration::{DeclarationDraft, DeclarationRepository, DeclarationStatus};
use crate::domain::resolution::{EffectiveCache, ScopeTarget, ValueResolver};
use crate::domain::value::{ValueDraft, ValueRepository};
use crate::infra::storage::access_repo::AccessRepo;
use crate::infra::storage::category_repo::CategoryRepo;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::infra::storage::value_repo::ValueRepo;
use crate::infra::type_validator::GtsTypeValidator;

/// Makes the failure a double answers with, anew each time: the error is not
/// `Clone`.
pub type Failure = fn() -> DomainError;

/// What the types registry refuses a caller with; none until a test sets one.
pub type CallerRefusal = Arc<Mutex<Option<Failure>>>;

/// A registry standing in for the value-type catalogue.
#[derive(Default)]
pub struct FakeSource {
    /// The document each type was authored with, by type id.
    pub schemas: HashMap<String, Value>,
    pub instances: HashSet<String>,
    /// The types that belong to a tenant and not to the platform.
    pub tenant_owned: HashSet<String>,
    pub unavailable: bool,
    /// How many more type lookups are answered before the registry goes down,
    /// where a test scripts it; no limit otherwise.
    pub lookups_left: Option<Arc<std::sync::atomic::AtomicUsize>>,
    /// What a type lookup made for a caller is refused with, where a test
    /// scripts it; the service's own lookups are answered all the same.
    pub caller_refusal: CallerRefusal,
    /// How many times a type schema was asked for.
    pub schema_lookups: std::sync::atomic::AtomicUsize,
    /// How many times instances were looked up, whatever the batch size.
    pub instance_lookups: std::sync::atomic::AtomicUsize,
}

impl FakeSource {
    /// A dynamic enumeration this source knows: the source as a registered
    /// type, and its members as instances derived from it.
    pub fn with_enum(self, source: &str, members: &[&str]) -> Self {
        let mut with_source = self.with_type(
            source,
            json!({ "$id": format!("gts://{source}"), "type": "string" }),
        );
        for member in members {
            with_source.instances.insert(format!("{source}{member}"));
        }
        with_source
    }

    pub fn with_type(mut self, id: &str, schema: Value) -> Self {
        self.schemas.insert(id.to_owned(), schema);
        self
    }

    /// As [`Self::with_type`], of a type some tenant owns.
    pub fn with_tenant_type(mut self, id: &str, schema: Value) -> Self {
        self.tenant_owned.insert(id.to_owned());
        self.with_type(id, schema)
    }

    /// A type derived from one this source already holds: the parent is the
    /// id minus its last segment, as the registry chains a derived type.
    pub fn with_derived_type(self, id: &str, schema: Value) -> Self {
        let parent = Self::chain(id).nth(1).expect("a derived type id");
        assert!(
            self.schemas.contains_key(parent),
            "the parent is registered first"
        );
        self.with_type(id, schema)
    }

    /// The type and every type it derives from, the type first.
    fn chain(id: &str) -> impl Iterator<Item = &str> {
        id.rmatch_indices('~').map(|(end, _)| &id[..=end])
    }

    /// A document with every type it refers to written out in place, as the
    /// registry materializes it.
    fn resolved(&self, document: &Value) -> Value {
        match document {
            Value::Object(fields) => {
                if let Some(target) = fields
                    .get("$ref")
                    .and_then(Value::as_str)
                    .and_then(|target| target.strip_prefix("gts://"))
                {
                    let mut target = self.resolved(&self.schemas[target]);
                    if let Some(target) = target.as_object_mut() {
                        target.remove("$id");
                    }
                    return target;
                }
                fields
                    .iter()
                    .map(|(name, value)| (name.clone(), self.resolved(value)))
                    .collect::<serde_json::Map<_, _>>()
                    .into()
            }
            Value::Array(items) => items.iter().map(|item| self.resolved(item)).collect(),
            other => other.clone(),
        }
    }

    /// What the registry answers of a type: its documents, the traits of the
    /// chain merged with the nearest level's winning.
    fn registered(&self, id: &str) -> Option<RegisteredType> {
        let own = self.schemas.get(id)?;
        let authored: Vec<Value> = Self::chain(id)
            .map(|level| self.schemas[level].clone())
            .collect();
        let mut traits = serde_json::Map::new();
        for level in authored.iter().rev() {
            if let Some(Value::Object(stated)) = level.get("x-gts-traits") {
                traits.extend(stated.clone());
            }
        }
        Some(RegisteredType {
            authored,
            resolved_schema: self.resolved(own),
            effective_traits: traits.into(),
            tenant_owned: self.tenant_owned.contains(id),
        })
    }

    pub fn with_instance(mut self, id: &str) -> Self {
        self.instances.insert(id.to_owned());
        self
    }
}

#[async_trait]
impl SchemaSource for FakeSource {
    async fn type_schema(
        &self,
        reader: TypeReader<'_>,
        type_id: &str,
    ) -> Result<Option<RegisteredType>, DomainError> {
        self.schema_lookups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let TypeReader::Caller(_) = reader
            && let Some(refusal) = *self.caller_refusal.lock().expect("refusal lock")
        {
            return Err(refusal());
        }
        let spent = self.lookups_left.as_ref().is_some_and(|left| {
            left.fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_err()
        });
        if self.unavailable || spent {
            return Err(DomainError::Unavailable {
                detail: "registry down".to_owned(),
            });
        }
        Ok(self.registered(type_id))
    }

    async fn resolve_instances(
        &self,
        _reader: TypeReader<'_>,
        instance_ids: &[&str],
    ) -> Result<HashMap<String, String>, DomainError> {
        self.instance_lookups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // As the registry answers: an instance with the type it is registered
        // under — the id up to and including its last `~`.
        Ok(instance_ids
            .iter()
            .filter(|id| self.instances.contains(**id))
            .map(|id| {
                let type_end = id.rfind('~').map_or(id.len(), |i| i + 1);
                ((*id).to_owned(), id[..type_end].to_owned())
            })
            .collect())
    }
}

/// An audit sink that keeps what it was given — and, when told to, refuses
/// the record about one key, standing in for a store that fails at exactly
/// that point of a mutation.
#[derive(Default)]
pub struct RecordingAudit {
    pub records: Mutex<Vec<AuditRecord>>,
    /// The declaration key whose record is refused; every other is kept.
    pub fail_on_key: Mutex<Option<String>>,
    /// For each record of `records`, whether it was appended by a task that
    /// held a transaction: such a record goes with that transaction, and one
    /// appended outside stays whatever becomes of it.
    pub in_transaction: Mutex<Vec<bool>>,
}

impl RecordingAudit {
    /// A copy of every record the sink was handed, for assertions about the
    /// record itself rather than the shape of the sequence.
    pub fn records(&self) -> Vec<AuditRecord> {
        self.records.lock().expect("audit lock").clone()
    }

    pub fn operations(&self) -> Vec<&'static str> {
        self.records
            .lock()
            .expect("audit lock")
            .iter()
            .map(|r| r.operation.as_str())
            .collect()
    }
}

#[async_trait]
impl AuditSink for Arc<RecordingAudit> {
    async fn append<C: toolkit_db::secure::DBRunner>(
        &self,
        _conn: &C,
        _scope: &AccessScope,
        record: AuditRecord,
    ) -> Result<(), DomainError> {
        let refused = self
            .fail_on_key
            .lock()
            .expect("audit lock")
            .as_deref()
            .is_some_and(|key| key == record.declaration_key);
        if refused {
            return Err(DomainError::Unavailable {
                detail: format!("audit store down for `{}`", record.declaration_key),
            });
        }
        self.records.lock().expect("audit lock").push(record);
        self.in_transaction
            .lock()
            .expect("audit lock")
            .push(toolkit_db::secure::in_transaction_for_testing());
        Ok(())
    }
}

/// A sink that refuses every record, standing in for a database that cannot
/// take the row: the mutation must roll back with it.
pub struct FailingSink;

#[async_trait]
impl AuditSink for FailingSink {
    async fn append<C: toolkit_db::secure::DBRunner>(
        &self,
        _conn: &C,
        _scope: &AccessScope,
        _record: AuditRecord,
    ) -> Result<(), DomainError> {
        Err(DomainError::Unavailable {
            detail: "audit store down".to_owned(),
        })
    }
}

/// A platform scope with a fixed root tenant.
pub struct FixedScope(pub Uuid);

#[async_trait]
impl PlatformScope for FixedScope {
    async fn root_tenant(&self) -> Result<Uuid, DomainError> {
        Ok(self.0)
    }
}

/// A platform scope with a fixed root tenant that can stop answering: the
/// Tenant Resolver going away from under a read.
pub struct SwitchableScope {
    root: Uuid,
    down: std::sync::atomic::AtomicBool,
}

impl SwitchableScope {
    pub fn new(root: Uuid) -> Self {
        Self {
            root,
            down: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Fail every `root_tenant` from now on.
    pub fn go_down(&self) {
        self.down.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl PlatformScope for SwitchableScope {
    async fn root_tenant(&self) -> Result<Uuid, DomainError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable {
                detail: "tenant resolver down".to_owned(),
            });
        }
        Ok(self.root)
    }
}

/// A setting-type registrar that records the keys it was asked to register,
/// can be told to fail, and — like the real registry — remembers the value
/// type registered for each key and refuses a different one for it.
#[derive(Default)]
pub struct RecordingRegistrar {
    pub registered: Mutex<Vec<(String, String)>>,
    pub fail: bool,
    /// The vendor the registry's policy admits no new type of, if any.
    pub not_admitted: Mutex<Option<&'static str>>,
    /// What the registration of a key is refused with, by key.
    pub refused: Mutex<HashMap<String, Failure>>,
}

#[async_trait]
impl SettingTypeRegistrar for RecordingRegistrar {
    async fn register_setting_type(
        &self,
        key: &SettingKey,
        value_type_id: &str,
    ) -> Result<(), DomainError> {
        if self.fail {
            return Err(DomainError::Unavailable {
                detail: "types registry down".to_owned(),
            });
        }
        let mut registered = self.registered.lock().expect("registrar lock");
        let key = key.to_string();
        if let Some(refusal) = self.refused.lock().expect("refusals lock").get(&key) {
            return Err(refusal());
        }
        // As the registry's policy does: it decides on a new type alone.
        if let Some(vendor) = *self.not_admitted.lock().expect("policy lock")
            && key.contains(&format!("~{vendor}."))
            && !registered.iter().any(|(k, _)| *k == key)
        {
            return Err(DomainError::Validation {
                field: "vendor".to_owned(),
                code: crate::field::VENDOR_NOT_ADMITTED,
                message: format!("no new setting under `{key}`"),
            });
        }
        // The real registrar answers an already-registered key by comparing
        // the type it holds with the one asked for (`confirm_same_type`).
        if let Some((_, held)) = registered.iter().find(|(k, _)| *k == key)
            && held != value_type_id
        {
            return Err(DomainError::Conflict {
                detail: format!(
                    "the type registered for `{key}` narrows its payload to `gts://{held}`, not \
                     to `gts://{value_type_id}`; the declaration's value type and its \
                     registered type would disagree"
                ),
            });
        }
        registered.push((key, value_type_id.to_owned()));
        Ok(())
    }
}

/// A fresh in-memory `SQLite` database with this gear's migrations applied.
///
/// One connection, because `SQLite` `:memory:` is per-connection: every
/// repository and every transaction must see the same schema and data.
pub async fn sqlite_provider() -> Arc<DBProvider<DbError>> {
    let db = connect_db("sqlite::memory:", sqlite_opts())
        .await
        .expect("in-memory sqlite connects");
    migrated(db).await
}

/// A database with no migration applied: every read of the gear's tables fails
/// as a database that cannot answer does.
pub async fn sqlite_provider_unmigrated() -> Arc<DBProvider<DbError>> {
    Arc::new(DBProvider::new(
        connect_db("sqlite::memory:", sqlite_opts())
            .await
            .expect("in-memory sqlite connects"),
    ))
}

/// As [`sqlite_provider`], with a pool that gives up on a busy connection after
/// `wait`: a transaction that begins while another holds the one connection
/// fails to begin, as an exhausted pool does.
pub async fn sqlite_provider_acquiring_within(wait: Duration) -> Arc<DBProvider<DbError>> {
    let db = connect_db(
        "sqlite::memory:",
        ConnectOpts {
            acquire_timeout: Some(wait),
            ..sqlite_opts()
        },
    )
    .await
    .expect("in-memory sqlite connects");
    migrated(db).await
}

/// As [`sqlite_provider`], with every statement recorded: for a test that
/// pins how many round trips an operation takes, which no timing assertion
/// could do without flaking. The recorder attaches before the connection is
/// wrapped, the only point `SeaORM` lets it.
pub async fn sqlite_provider_recorded() -> (Arc<DBProvider<DbError>>, QueryRecorder) {
    let (db, recorder) =
        toolkit_db::test_support::connect_with_recorder("sqlite::memory:", sqlite_opts())
            .await
            .expect("in-memory sqlite connects with a recorder");
    (migrated(db).await, recorder)
}

/// A second, raw view of a file-backed `SQLite` database: what a test reads
/// a stored column through, or rewrites a row with, where no repository
/// reaches — a column the entity has no field for yet, a row as an older
/// release left it. The file is removed with the probe.
pub struct Probe {
    pub raw: sea_orm::DatabaseConnection,
    paths: Vec<std::path::PathBuf>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        for path in &self.paths {
            std::fs::remove_file(path).ok();
        }
    }
}

/// As [`sqlite_provider`], over a file a [`Probe`] also opens.
pub async fn sqlite_provider_probed() -> (Arc<DBProvider<DbError>>, Probe) {
    let file = std::env::temp_dir().join(format!("settings-service-probe-{}.db", Uuid::new_v4()));
    let url = format!(
        "{}?mode=rwc",
        toolkit_db::sqlite_file_dsn(&file).expect("SQLite test path is UTF-8")
    );
    let db = connect_db(&url, sqlite_opts())
        .await
        .expect("a file-backed sqlite connects");
    let provider = migrated(db).await;
    let raw = sea_orm::Database::connect(&url)
        .await
        .expect("the probe connects to the same file");
    let paths = ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| std::path::PathBuf::from(format!("{}{suffix}", file.display())))
        .collect();
    (provider, Probe { raw, paths })
}

fn sqlite_opts() -> ConnectOpts {
    ConnectOpts {
        max_conns: Some(1),
        min_conns: Some(1),
        ..Default::default()
    }
}

/// The harness's last migration: the connection stops enforcing `CHECK`
/// constraints. The provider never hands out its connection, and the one
/// connection of an in-memory database carries the pragma for the rest of the
/// test — the way to store what the schema refuses, an `activation` record
/// with an outcome the service does not know.
#[derive(sea_orm_migration::prelude::DeriveMigrationName)]
struct IgnoreCheckConstraints;

#[allow(elided_lifetimes_in_paths)]
#[async_trait]
impl sea_orm_migration::MigrationTrait for IgnoreCheckConstraints {
    async fn up(
        &self,
        manager: &sea_orm_migration::SchemaManager,
    ) -> Result<(), sea_orm_migration::sea_orm::DbErr> {
        use sea_orm_migration::sea_orm::ConnectionTrait as _;
        manager
            .get_connection()
            .execute_unprepared("PRAGMA ignore_check_constraints = ON")
            .await
            .map(|_| ())
    }
}

/// As [`sqlite_provider`], on a connection that no longer enforces `CHECK`
/// constraints.
pub async fn sqlite_provider_ignoring_checks() -> Arc<DBProvider<DbError>> {
    let db = connect_db("sqlite::memory:", sqlite_opts())
        .await
        .expect("in-memory sqlite connects");
    let mut migrations = crate::infra::storage::migrations::Migrator::migrations();
    migrations.push(Box::new(IgnoreCheckConstraints));
    run_migrations_for_testing(&db, migrations)
        .await
        .map_err(|e| e.to_string())
        .expect("migrations apply on sqlite");
    Arc::new(DBProvider::new(db))
}

async fn migrated(db: Db) -> Arc<DBProvider<DbError>> {
    run_migrations_for_testing(
        &db,
        crate::infra::storage::migrations::Migrator::migrations(),
    )
    .await
    .map_err(|e| e.to_string())
    .expect("migrations apply on sqlite");
    Arc::new(DBProvider::new(db))
}

/// An in-memory tenant tree standing in for the tenant resolver.
///
/// `parents` maps every tenant to its parent, `None` for the root. A tenant in
/// `standalone` is a barrier: administration from above cannot reach it, while
/// runtime resolution still walks through it to the root.
#[derive(Default)]
pub struct FakeHierarchy {
    /// Exercise the real connection guard used by the database-backed tenant
    /// resolver, while keeping the fixture topology deterministic.
    pub connection_guard: Mutex<Option<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>>,
    pub parents: Mutex<HashMap<Uuid, Option<Uuid>>>,
    pub standalone: Mutex<HashSet<Uuid>>,
    pub chain_calls: std::sync::atomic::AtomicUsize,
    pub unavailable: std::sync::atomic::AtomicBool,
    /// Fail every `chain` call with the resolver's own fault rather than an
    /// outage: a dependency answering with something broken.
    pub broken: std::sync::atomic::AtomicBool,
    /// The subtree and standalone tests alone fail as unavailable, the chain
    /// still answering: a resolver that goes down at the gate of one read.
    pub membership_unavailable: std::sync::atomic::AtomicBool,
    /// How many of the next `chain` calls fail as unavailable before the
    /// resolver answers again: a transient outage, not a standing one.
    pub failing_chains: std::sync::atomic::AtomicUsize,
    /// Runs once, from inside the next `chain` lookup: what a test makes
    /// happen while a resolve is mid-walk — a write that evicts, for one.
    pub on_chain: Mutex<Option<ChainHook>>,
    /// Report every bounded walk as cut short: a subtree larger than any
    /// budget, without building one.
    pub truncate_subtrees: std::sync::atomic::AtomicBool,
    /// How many bounded walks were asked for: what a caller resolving a whole
    /// subtree asks once, however many descendants it holds.
    pub subtree_calls: std::sync::atomic::AtomicUsize,
    /// Never answer a bounded walk: a tenant resolver that has stopped
    /// answering, for the time budget a walk runs under.
    pub stall_subtrees: std::sync::atomic::AtomicBool,
    /// Tenants the standalone test answers `NotFound` for although the tree
    /// holds them: a resolver that lost the tenant between two questions.
    pub unknown_to_standalone: Mutex<HashSet<Uuid>>,
    /// Tenants whose chain fails as unavailable while every other chain still
    /// answers: a resolver down for one tenant's lookup only.
    pub failing_chain_for: Mutex<HashSet<Uuid>>,
}

/// What [`FakeHierarchy::on_chain`] runs.
pub type ChainHook = Box<dyn Fn() + Send + Sync>;

impl FakeHierarchy {
    pub fn with_tenant(self, id: Uuid, parent: Option<Uuid>) -> Self {
        self.parents.lock().expect("lock").insert(id, parent);
        self
    }

    pub fn with_standalone(self, id: Uuid) -> Self {
        self.standalone.lock().expect("lock").insert(id);
        self
    }

    /// Make every `chain` call fail as an internal fault of the resolver.
    pub fn set_broken(&self, broken: bool) {
        self.broken
            .store(broken, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable
            .store(unavailable, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make the subtree and standalone tests fail as unavailable, or stop.
    pub fn set_membership_unavailable(&self, unavailable: bool) {
        self.membership_unavailable
            .store(unavailable, std::sync::atomic::Ordering::SeqCst);
    }

    fn membership_down(&self) -> Result<(), DomainError> {
        if self
            .membership_unavailable
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(DomainError::Unavailable {
                detail: "tenant resolver down".to_owned(),
            });
        }
        Ok(())
    }

    /// Fail the next `n` `chain` calls, then answer normally.
    pub fn fail_next_chains(&self, n: usize) {
        self.failing_chains
            .store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make the standalone test answer `NotFound` for `tenant`.
    pub fn forget_for_standalone(&self, tenant: Uuid) {
        self.unknown_to_standalone
            .lock()
            .expect("lock")
            .insert(tenant);
    }

    /// Fail the chain of `tenant`, and of it alone, as unavailable.
    pub fn fail_chain_for(&self, tenant: Uuid) {
        self.failing_chain_for.lock().expect("lock").insert(tenant);
    }

    pub fn chain_calls(&self) -> usize {
        self.chain_calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn subtree_calls(&self) -> usize {
        self.subtree_calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Add a tenant below `parent` to a tree already handed out.
    pub fn add_tenant(&self, id: Uuid, parent: Uuid) {
        self.parents.lock().expect("lock").insert(id, Some(parent));
    }

    /// Move a tenant to another parent in a tree already handed out; the
    /// tenant's own subtree goes with it. `add_tenant` overwrites the parent
    /// too, so this is the same operation under the name a re-parent test
    /// reads.
    pub fn reparent(&self, id: Uuid, new_parent: Uuid) {
        self.add_tenant(id, new_parent);
    }

    /// Delete a tenant from a tree already handed out: it is on no chain and
    /// in no subtree from then on.
    pub fn remove_tenant(&self, id: Uuid) {
        self.parents.lock().expect("lock").remove(&id);
    }

    /// Every tenant below `tenant` that administration from it can reach:
    /// standalone subtrees left out.
    async fn reachable(&self, tenant: Uuid) -> Result<Vec<Uuid>, DomainError> {
        let ids: Vec<Uuid> = self.parents.lock().expect("lock").keys().copied().collect();
        let mut out = Vec::new();
        for candidate in ids {
            if candidate != tenant && self.is_within_subtree(tenant, candidate).await? {
                out.push(candidate);
            }
        }
        Ok(out)
    }

    fn path_to_root(&self, tenant: Uuid) -> Result<Vec<Uuid>, DomainError> {
        let parents = self.parents.lock().expect("lock");
        let mut path = vec![tenant];
        let mut cursor = tenant;
        loop {
            match parents.get(&cursor) {
                Some(Some(parent)) => {
                    path.push(*parent);
                    cursor = *parent;
                }
                Some(None) => return Ok(path),
                None => {
                    return Err(DomainError::NotFound { resource: "tenant" });
                }
            }
        }
    }
}

impl FakeHierarchy {
    /// Ask the database for a fresh connection when a guard is installed, as
    /// the database-backed tenant resolver does on every call. Inside an open
    /// transaction toolkit-db's task-local guard refuses it, which surfaces
    /// here as `Unavailable` — the failure a resolver call made from inside a
    /// settings transaction produces in a deployment.
    fn check_connection_guard(&self) -> Result<(), DomainError> {
        if let Some(db) = self.connection_guard.lock().expect("lock").as_ref() {
            db.conn().map_err(|error| DomainError::Unavailable {
                detail: error.to_string(),
            })?;
        }
        Ok(())
    }
}

#[async_trait]
impl TenantHierarchy for FakeHierarchy {
    async fn chain(&self, tenant: Uuid) -> Result<Vec<Uuid>, DomainError> {
        self.check_connection_guard()?;
        self.chain_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let transient = self
            .failing_chains
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_ok();
        let failing_here = self
            .failing_chain_for
            .lock()
            .expect("lock")
            .contains(&tenant);
        if transient || failing_here || self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable {
                detail: "tenant resolver down".to_owned(),
            });
        }
        if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Internal {
                diagnostic: "tenant resolver answered with something broken".to_owned(),
            });
        }
        if let Some(hook) = self.on_chain.lock().expect("lock").take() {
            hook();
        }
        let mut path = self.path_to_root(tenant)?;
        path.reverse();
        Ok(path)
    }

    async fn is_within_subtree(&self, caller: Uuid, target: Uuid) -> Result<bool, DomainError> {
        self.check_connection_guard()?;
        if caller == target {
            return Ok(true);
        }
        self.membership_down()?;
        let path = self.path_to_root(target)?;
        let standalone = self.standalone.lock().expect("lock");
        // Walk up from the target; a barrier strictly below the caller seals
        // the subtree it roots, the target itself included.
        for tenant in &path {
            if *tenant == caller {
                return Ok(true);
            }
            if standalone.contains(tenant) {
                return Ok(false);
            }
        }
        Ok(false)
    }

    async fn is_standalone(&self, tenant: Uuid) -> Result<bool, DomainError> {
        self.check_connection_guard()?;
        self.membership_down()?;
        if self
            .unknown_to_standalone
            .lock()
            .expect("lock")
            .contains(&tenant)
        {
            return Err(DomainError::NotFound { resource: "tenant" });
        }
        self.path_to_root(tenant)?;
        Ok(self.standalone.lock().expect("lock").contains(&tenant))
    }

    async fn subtree(&self, tenant: Uuid, budget: usize) -> Result<Subtree, DomainError> {
        self.check_connection_guard()?;
        self.subtree_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self
            .stall_subtrees
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            std::future::pending::<()>().await;
        }
        let reachable = self.reachable(tenant).await?;
        let parents = self.parents.lock().expect("lock").clone();
        let mut order = Vec::new();
        let mut parent = HashMap::new();
        let mut queue = std::collections::VecDeque::from([tenant]);
        let mut truncated = false;
        while let Some(next) = queue.pop_front() {
            let mut kids: Vec<Uuid> = reachable
                .iter()
                .copied()
                .filter(|c| parents.get(c) == Some(&Some(next)))
                .collect();
            kids.sort();
            for kid in kids {
                if order.len() >= budget {
                    truncated = true;
                    break;
                }
                order.push(kid);
                parent.insert(kid, next);
                queue.push_back(kid);
            }
            if truncated {
                break;
            }
        }
        if self
            .truncate_subtrees
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            truncated = true;
        }
        Ok(Subtree {
            order,
            parent,
            truncated,
        })
    }
}

// ---- The resolution harness: tree `root → a → b`, `c` a sibling of `a`, `s` a
// standalone child of `a`; a category, declarations and rows written through
// the real repositories over an in-memory database.

pub const BOOL: &str = "gts.cf.core.settings.type_bool_flag.v1~";
pub const SECRET: &str = "gts.cf.core.settings.type_secret_string.v1~";
/// A plain string, for the settings whose values are personal data rather than
/// credentials: classified `pii`, held inline, masked without the entitlement.
pub const TEXT: &str = "gts.cf.core.settings.type_plain_text.v1~";

/// A setting some administrator already declared: a GTS type of its own,
/// derived from the abstract base, and not a value type.
pub const DECLARED_SETTING: &str =
    "gts.cf.core.settings.setting_type.v1~acme.settings.network.already_declared.v1~";
/// A value type a module registered in its own namespace.
pub const MODULE_TYPE: &str = "gts.acme.demo.values.retry_limit.v1~";

/// A module's type whose schema takes a property's shape from another type by
/// `gts://`, outside its own parent chain.
pub const REFERRING_TYPE: &str = "gts.acme.demo.values.wrapper.v1~";

/// The schema of [`REFERRING_TYPE`].
pub fn referring_type_schema() -> Value {
    json!({
        "$id": format!("gts://{REFERRING_TYPE}"),
        "type": "object",
        "properties": { "inner": { "$ref": format!("gts://{MODULE_TYPE}") } }
    })
}

/// A module's type whose schema does not build into a validator: registered,
/// and no value of it can be checked.
pub const UNBUILDABLE_TYPE: &str = "gts.acme.demo.values.unbuildable.v1~";

/// The schema of [`UNBUILDABLE_TYPE`]: `pattern` is no regular expression.
pub fn unbuildable_type_schema(pattern: &str) -> Value {
    json!({
        "$id": format!("gts://{UNBUILDABLE_TYPE}"),
        "type": "object",
        "properties": { "inner": { "type": "string", "pattern": pattern } }
    })
}

/// Ids that are not GTS type ids: a bare word, and an instance id — a type id
/// names its type up to a trailing `~`, and neither ends in one.
pub const NOT_TYPE_IDS: [&str; 2] = [
    "string",
    "gts.acme.demo.values.retry_limit.v1~acme.demo.values.default.v1",
];

/// A hub holding both of the registry's contracts, answered by `registry`.
pub fn hub_over(registry: &Arc<MockTypesRegistry>) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    hub
}

/// The adapter the gear reads the registry through, over the registry's own
/// test double holding the boolean catalogue type.
pub fn registry_types() -> RegistryTypes {
    let registry = Arc::new(MockTypesRegistry::new());
    registry.seed(
        BOOL,
        json!({
            "$id": format!("gts://{BOOL}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "boolean"
        }),
    );
    RegistryTypes::new(hub_over(&registry))
}

/// The catalogue the resolution tests run over, and beside it what the real
/// registry also holds: the abstract base every setting derives from, one
/// declared setting as the registrar registers it, and a module's value type.
pub fn resolution_catalogue() -> FakeSource {
    let declared = SettingKey::parse(DECLARED_SETTING).expect("a setting key");
    FakeSource::default()
        .with_type(
            settings_service_sdk::gts::SETTING_TYPE_BASE,
            settings_service_sdk::gts::setting_type_base_schema(),
        )
        .with_derived_type(
            DECLARED_SETTING,
            crate::infra::setting_type_registrar::setting_type_schema(&declared, BOOL),
        )
        .with_type(
            MODULE_TYPE,
            json!({ "$id": format!("gts://{MODULE_TYPE}"), "type": "integer", "minimum": 0 }),
        )
        .with_type(
            BOOL,
            json!({ "$id": format!("gts://{BOOL}"), "type": "boolean" }),
        )
        .with_type(
            SECRET,
            json!({
                "$id": format!("gts://{SECRET}"),
                "type": "string",
                "x-gts-traits": { "secret": true }
            }),
        )
        .with_type(
            TEXT,
            json!({ "$id": format!("gts://{TEXT}"), "type": "string" }),
        )
}

pub struct Tree {
    pub root: Uuid,
    pub a: Uuid,
    pub b: Uuid,
    pub c: Uuid,
    pub s: Uuid,
}

impl Tree {
    pub fn new() -> Self {
        Self {
            root: Uuid::new_v4(),
            a: Uuid::new_v4(),
            b: Uuid::new_v4(),
            c: Uuid::new_v4(),
            s: Uuid::new_v4(),
        }
    }

    pub fn hierarchy(&self) -> FakeHierarchy {
        FakeHierarchy::default()
            .with_tenant(self.root, None)
            .with_tenant(self.a, Some(self.root))
            .with_tenant(self.b, Some(self.a))
            .with_tenant(self.c, Some(self.root))
            .with_tenant(self.s, Some(self.a))
            .with_standalone(self.s)
    }
}

pub struct ResolutionHarness {
    pub db: Arc<DBProvider<DbError>>,
    pub tree: Tree,
    pub hierarchy: Arc<FakeHierarchy>,
    pub cache: Arc<EffectiveCache>,
    pub resolver: Arc<ValueResolver<DeclarationRepo, ValueRepo, AccessRepo>>,
    /// The platform scope the resolver asks for the root tenant, which a test
    /// can take down.
    pub platform: Arc<SwitchableScope>,
    /// How many more value types the resolver is told of before the registry
    /// it asks goes down: no limit until a test sets one.
    pub type_lookups_left: Arc<std::sync::atomic::AtomicUsize>,
    /// What the registry refuses a caller's type lookup with, once a test
    /// sets it.
    pub caller_refusal: CallerRefusal,
    category_id: Uuid,
}

impl ResolutionHarness {
    pub async fn new() -> Self {
        Self::with_ttl(Duration::from_secs(30)).await
    }

    pub async fn with_ttl(ttl: Duration) -> Self {
        Self::over(sqlite_provider().await, ttl).await
    }

    /// A harness whose database no longer enforces `CHECK` constraints.
    pub async fn ignoring_checks() -> Self {
        Self::over(
            sqlite_provider_ignoring_checks().await,
            Duration::from_secs(30),
        )
        .await
    }

    /// A harness whose database records every statement.
    pub async fn recorded() -> (Self, QueryRecorder) {
        let (db, recorder) = sqlite_provider_recorded().await;
        (Self::over(db, Duration::from_secs(30)).await, recorder)
    }

    /// A harness over a file-backed database, with the probe that reads it
    /// raw.
    pub async fn probed() -> (Self, Probe) {
        let (db, probe) = sqlite_provider_probed().await;
        (Self::over(db, Duration::from_secs(30)).await, probe)
    }

    async fn over(db: Arc<DBProvider<DbError>>, ttl: Duration) -> Self {
        let tree = Tree::new();
        let hierarchy = Arc::new(tree.hierarchy());
        let cache = Arc::new(EffectiveCache::new(ttl));
        let platform = Arc::new(SwitchableScope::new(tree.root));
        let type_lookups_left = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let caller_refusal = CallerRefusal::default();
        let resolver = Arc::new(ValueResolver::new(
            DeclarationRepo,
            ValueRepo,
            AccessRepo,
            Arc::clone(&hierarchy) as Arc<dyn crate::domain::resolution::TenantHierarchy>,
            Arc::clone(&platform) as Arc<dyn PlatformScope>,
            Arc::new(GtsTypeValidator::new(FakeSource {
                lookups_left: Some(Arc::clone(&type_lookups_left)),
                caller_refusal: Arc::clone(&caller_refusal),
                ..resolution_catalogue()
            })),
            Arc::clone(&cache),
        ));
        let conn = db.conn().expect("connection");
        let category = CategoryRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                CategoryDraft {
                    key: CategoryKey::parse("network").expect("slug"),
                    name: "network".to_owned(),
                    description: None,
                    domain_affinity: None,
                    sort_order: 0,
                    icon: None,
                },
            )
            .await
            .expect("category");
        Self {
            db,
            tree,
            hierarchy,
            cache,
            resolver,
            platform,
            type_lookups_left,
            caller_refusal,
            category_id: category.id,
        }
    }

    #[allow(clippy::unused_self)]
    /// The category every harness declaration files under.
    pub fn category_id(&self) -> Uuid {
        self.category_id
    }

    #[allow(clippy::unused_self)]
    pub fn key(&self, name: &str) -> SettingKey {
        SettingKey::contributed("cf", "demo", "network", name, NonZeroU32::MIN).expect("key")
    }

    /// Declare a setting, returning its id.
    pub async fn declare(&self, name: &str, scope_class: &str, default: Value) -> Uuid {
        self.declare_typed(name, scope_class, default, BOOL, "public")
            .await
    }

    /// Declare a public boolean-shaped setting carrying a `display_name`, as a
    /// module's contribution would: the one field `declare` leaves unset.
    pub async fn declare_labelled(
        &self,
        name: &str,
        scope_class: &str,
        default: Value,
        display_name: &str,
    ) -> Uuid {
        let conn = self.db.conn().expect("connection");
        DeclarationRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                DeclarationDraft {
                    key: self.key(name).to_string(),
                    leaf_slug: name.to_owned(),
                    value_type_id: BOOL.to_owned(),
                    category_id: self.category_id,
                    default_value: default,
                    scope_class: scope_class.to_owned(),
                    mode: "standard".to_owned(),
                    requires_step_up: true,
                    anonymous_exposable: false,
                    domain_affinity: None,
                    has_secret_trait: false,
                    data_classification: "public".to_owned(),
                    source: "module_contributed".to_owned(),
                    owner_module: Some("test".to_owned()),
                    licence_feature: None,
                    display_name: Some(display_name.to_owned()),
                    description: None,
                    created_by: "test".to_owned(),
                },
            )
            .await
            .expect("declaration")
            .id
    }

    /// Declare a public setting carrying a `description`, the free-text field
    /// `declare` leaves unset.
    pub async fn declare_described(
        &self,
        name: &str,
        scope_class: &str,
        default: Value,
        description: &str,
    ) -> Uuid {
        let conn = self.db.conn().expect("connection");
        DeclarationRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                DeclarationDraft {
                    key: self.key(name).to_string(),
                    leaf_slug: name.to_owned(),
                    value_type_id: BOOL.to_owned(),
                    category_id: self.category_id,
                    default_value: default,
                    scope_class: scope_class.to_owned(),
                    mode: "standard".to_owned(),
                    requires_step_up: true,
                    anonymous_exposable: false,
                    domain_affinity: None,
                    has_secret_trait: false,
                    data_classification: "public".to_owned(),
                    source: "module_contributed".to_owned(),
                    owner_module: Some("test".to_owned()),
                    licence_feature: None,
                    display_name: None,
                    description: Some(description.to_owned()),
                    created_by: "test".to_owned(),
                },
            )
            .await
            .expect("declaration")
            .id
    }

    pub async fn declare_typed(
        &self,
        name: &str,
        scope_class: &str,
        default: Value,
        value_type_id: &str,
        classification: &str,
    ) -> Uuid {
        self.declare_in(
            self.category_id,
            name,
            scope_class,
            default,
            value_type_id,
            classification,
        )
        .await
    }

    /// A second category beside the harness's own, by slug.
    pub async fn add_category(&self, slug: &str) -> Uuid {
        let conn = self.db.conn().expect("connection");
        CategoryRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                CategoryDraft {
                    key: CategoryKey::parse(slug).expect("slug"),
                    name: slug.to_owned(),
                    description: None,
                    domain_affinity: None,
                    sort_order: 0,
                    icon: None,
                },
            )
            .await
            .expect("category")
            .id
    }

    /// Declare a setting in a named category; its key still carries the
    /// harness's `network` segment, so the key names one category and the
    /// row another — what a filter on `category_id` must follow.
    pub async fn declare_in(
        &self,
        category_id: Uuid,
        name: &str,
        scope_class: &str,
        default: Value,
        value_type_id: &str,
        classification: &str,
    ) -> Uuid {
        let conn = self.db.conn().expect("connection");
        let key = self.key(name);
        DeclarationRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                DeclarationDraft {
                    key: key.to_string(),
                    leaf_slug: name.to_owned(),
                    value_type_id: value_type_id.to_owned(),
                    category_id,
                    default_value: default,
                    scope_class: scope_class.to_owned(),
                    mode: "standard".to_owned(),
                    requires_step_up: true,
                    anonymous_exposable: false,
                    domain_affinity: None,
                    has_secret_trait: classification == "secret",
                    data_classification: classification.to_owned(),
                    source: "module_contributed".to_owned(),
                    owner_module: Some("test".to_owned()),
                    licence_feature: None,
                    display_name: None,
                    description: None,
                    created_by: "test".to_owned(),
                },
            )
            .await
            .expect("declaration")
            .id
    }

    /// Classify a declaration anew — what an administrator's `PATCH` of
    /// `data_classification` does to the row — the rest of its metadata as
    /// `declare` leaves it.
    pub async fn reclassify(&self, declaration_id: Uuid, classification: &str) {
        let conn = self.db.conn().expect("connection");
        DeclarationRepo
            .update_metadata(
                &conn,
                &AccessScope::allow_all(),
                declaration_id,
                crate::domain::declaration::DeclarationMetadata {
                    mode: "standard".to_owned(),
                    display_name: None,
                    description: None,
                    domain_affinity: None,
                    licence_feature: None,
                    data_classification: classification.to_owned(),
                    requires_step_up: true,
                    anonymous_exposable: false,
                },
                None,
                true,
            )
            .await
            .expect("metadata");
    }

    /// Bind a declaration to an administrative domain, the rest of its
    /// metadata as `declare` leaves it.
    pub async fn bind_domain(&self, declaration_id: Uuid, domain: &str) {
        let conn = self.db.conn().expect("connection");
        DeclarationRepo
            .update_metadata(
                &conn,
                &AccessScope::allow_all(),
                declaration_id,
                crate::domain::declaration::DeclarationMetadata {
                    mode: "standard".to_owned(),
                    display_name: None,
                    description: None,
                    domain_affinity: Some(domain.to_owned()),
                    licence_feature: None,
                    data_classification: "public".to_owned(),
                    requires_step_up: true,
                    anonymous_exposable: false,
                },
                None,
                true,
            )
            .await
            .expect("metadata");
    }

    /// Tag a declaration `advanced`, the rest of its metadata as `declare`
    /// leaves it.
    pub async fn tag_advanced(&self, declaration_id: Uuid) {
        let conn = self.db.conn().expect("connection");
        DeclarationRepo
            .update_metadata(
                &conn,
                &AccessScope::allow_all(),
                declaration_id,
                crate::domain::declaration::DeclarationMetadata {
                    mode: "advanced".to_owned(),
                    display_name: None,
                    description: None,
                    domain_affinity: None,
                    licence_feature: None,
                    data_classification: "public".to_owned(),
                    requires_step_up: true,
                    anonymous_exposable: false,
                },
                None,
                false,
            )
            .await
            .expect("metadata");
    }

    pub async fn retire(&self, declaration_id: Uuid) {
        let conn = self.db.conn().expect("connection");
        DeclarationRepo
            .set_status(
                &conn,
                &AccessScope::allow_all(),
                declaration_id,
                DeclarationStatus::Retired,
                None,
            )
            .await
            .expect("retire");
    }

    pub async fn set(&self, declaration_id: Uuid, tenant: Uuid, value: Value) {
        self.write(declaration_id, tenant, Some(value), None, false, "public")
            .await;
    }

    /// An override carrying the classification the writer would denormalize
    /// from its declaration — `pii`, for a row the corpus rules must see as
    /// personal data.
    pub async fn set_classified(
        &self,
        declaration_id: Uuid,
        tenant: Uuid,
        value: Value,
        classification: &str,
    ) {
        self.write(
            declaration_id,
            tenant,
            Some(value),
            None,
            false,
            classification,
        )
        .await;
    }

    pub async fn set_flagged(&self, declaration_id: Uuid, tenant: Uuid, value: Value) {
        self.write(declaration_id, tenant, Some(value), None, true, "public")
            .await;
    }

    /// An override that stopped validating, carrying the classification the
    /// writer would denormalize from its declaration: what a review row of a
    /// `pii` setting must be masked by.
    pub async fn set_flagged_classified(
        &self,
        declaration_id: Uuid,
        tenant: Uuid,
        value: Value,
        classification: &str,
    ) {
        self.write(
            declaration_id,
            tenant,
            Some(value),
            None,
            true,
            classification,
        )
        .await;
    }

    /// A secret override that stopped validating: held by reference, as every
    /// secret row is, and flagged for review.
    pub async fn set_flagged_secret(&self, declaration_id: Uuid, tenant: Uuid, secret_ref: &str) {
        self.write(
            declaration_id,
            tenant,
            None,
            Some(secret_ref.to_owned()),
            true,
            "secret",
        )
        .await;
    }

    pub async fn set_secret(&self, declaration_id: Uuid, tenant: Uuid, secret_ref: &str) {
        self.write(
            declaration_id,
            tenant,
            None,
            Some(secret_ref.to_owned()),
            false,
            "secret",
        )
        .await;
    }

    /// The declaration row, as the domain reads it.
    pub async fn load_declaration(&self, id: Uuid) -> crate::domain::declaration::Declaration {
        let conn = self.db.conn().expect("connection");
        let scope = AccessScope::allow_all();
        DeclarationRepo
            .find(
                &conn,
                &scope,
                &crate::domain::category::visibility::domain_visibility(&scope),
                id,
            )
            .await
            .expect("lookup")
            .expect("row")
    }

    /// A secret row carrying a subject, inserted through the entity: the write
    /// API is subject-less, so this is the only way such a row exists here.
    pub async fn set_subject_secret(&self, declaration_id: Uuid, tenant: Uuid, secret_ref: &str) {
        use sea_orm::ActiveValue::Set;
        let conn = self.db.conn().expect("connection");
        let at = time::OffsetDateTime::now_utc();
        let active = crate::infra::storage::entity::setting_value::ActiveModel {
            id: Set(Uuid::new_v4()),
            declaration_id: Set(declaration_id),
            tenant_id: Set(tenant),
            subject_type: Set(Some(crate::domain::stepup::USER_SUBJECT_TYPE.to_owned())),
            subject_id: Set(Some("subject-1".to_owned())),
            value: Set(None),
            secret_ref: Set(Some(secret_ref.to_owned())),
            data_classification: Set("secret".to_owned()),
            needs_review: Set(false),
            needs_review_detail: Set(None),
            last_change_at: Set(at),
            created_at: Set(at),
            updated_at: Set(at),
            set_by: Set("subject-1".to_owned()),
            set_by_tenant: Set(None),
        };
        toolkit_db::secure::secure_insert::<crate::infra::storage::entity::setting_value::Entity>(
            active,
            &AccessScope::allow_all(),
            &conn,
        )
        .await
        .expect("subject row");
    }

    /// A staged secret for a tenant, as a stage leaves it.
    pub async fn stage_secret(&self, declaration_id: Uuid, tenant: Uuid, secret_ref: &str) {
        use crate::domain::secrets::pending::{PendingSecretDraft, PendingSecretRepository};
        let conn = self.db.conn().expect("connection");
        crate::infra::storage::pending_secret_repo::PendingSecretRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                PendingSecretDraft {
                    declaration_id,
                    tenant_id: tenant,
                    subject_id: "subject-1".to_owned(),
                    secret_ref: secret_ref.to_owned(),
                    expires_at: time::OffsetDateTime::now_utc() + time::Duration::minutes(10),
                },
            )
            .await
            .expect("staged");
    }

    /// The row as the writer leaves it, `classification` denormalized from
    /// the declaration onto it — the column the corpus and the masking rules
    /// read.
    async fn write(
        &self,
        declaration_id: Uuid,
        tenant: Uuid,
        value: Option<Value>,
        secret_ref: Option<String>,
        flagged: bool,
        classification: &str,
    ) {
        let conn = self.db.conn().expect("connection");
        ValueRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                ValueDraft {
                    declaration_id,
                    tenant_id: tenant,
                    value,
                    secret_ref,
                    data_classification: classification.to_owned(),
                    needs_review: flagged,
                    needs_review_detail: flagged.then(|| "no longer validates".to_owned()),
                    set_by: format!("admin-of-{tenant}"),
                    // A row the repository inserts directly records no setter
                    // tenant: what an older release left, which the boundary
                    // withholds from every reader but a platform administrator.
                    set_by_tenant: None,
                },
            )
            .await
            .expect("value row");
    }

    /// A row attached to a subject: the subject track, which a read naming no
    /// subject never sees.
    pub async fn set_for_subject(&self, declaration_id: Uuid, tenant: Uuid, value: Value) {
        let conn = self.db.conn().expect("connection");
        let at = crate::infra::storage::clock::now();
        let active = crate::infra::storage::entity::setting_value::ActiveModel {
            id: sea_orm::ActiveValue::Set(Uuid::new_v4()),
            declaration_id: sea_orm::ActiveValue::Set(declaration_id),
            tenant_id: sea_orm::ActiveValue::Set(tenant),
            subject_type: sea_orm::ActiveValue::Set(Some("user".to_owned())),
            subject_id: sea_orm::ActiveValue::Set(Some("u-1".to_owned())),
            value: sea_orm::ActiveValue::Set(Some(value)),
            secret_ref: sea_orm::ActiveValue::Set(None),
            data_classification: sea_orm::ActiveValue::Set("public".to_owned()),
            needs_review: sea_orm::ActiveValue::Set(false),
            needs_review_detail: sea_orm::ActiveValue::Set(None),
            last_change_at: sea_orm::ActiveValue::Set(at),
            created_at: sea_orm::ActiveValue::Set(at),
            updated_at: sea_orm::ActiveValue::Set(at),
            set_by: sea_orm::ActiveValue::Set("subject-admin".to_owned()),
            set_by_tenant: sea_orm::ActiveValue::Set(None),
        };
        toolkit_db::secure::secure_insert::<crate::infra::storage::entity::setting_value::Entity>(
            active,
            &AccessScope::allow_all(),
            &conn,
        )
        .await
        .expect("subject row");
    }

    pub async fn resolve(
        &self,
        name: &str,
        target: ScopeTarget,
    ) -> Result<Arc<crate::domain::resolution::EffectiveValue>, DomainError> {
        let conn = self.db.conn().expect("connection");
        self.resolver
            .resolve(TypeReader::Service, &conn, &self.key(name), target)
            .await
    }
}

/// A Change Publisher that keeps what it was given.
#[derive(Default)]
pub struct RecordingPublisher {
    pub events: Mutex<Vec<crate::domain::ports::ValueEvent>>,
}

#[async_trait]
impl crate::domain::ports::ChangePublisher for RecordingPublisher {
    async fn publish(&self, event: crate::domain::ports::ValueEvent) {
        self.events.lock().expect("lock").push(event);
    }
}

/// A step-up verifier whose verdict the test fixes.
pub struct FixedStepUp {
    pub verdict: Result<(), crate::domain::stepup::StepUpRefusal>,
    pub requirement: crate::domain::stepup::StepUpRequirement,
}

impl FixedStepUp {
    pub fn verified() -> Self {
        Self {
            verdict: Ok(()),
            requirement: crate::domain::stepup::StepUpRequirement {
                max_age: Duration::from_mins(5),
                acr_values: Vec::new(),
                amr_values: Vec::new(),
            },
        }
    }

    pub fn refusing(refusal: crate::domain::stepup::StepUpRefusal) -> Self {
        Self {
            verdict: Err(refusal),
            ..Self::verified()
        }
    }
}

#[async_trait]
impl crate::domain::stepup::StepUpVerifier for FixedStepUp {
    async fn verify(
        &self,
        _token: Option<&str>,
        _subject: &crate::domain::stepup::StepUpSubject,
    ) -> Result<(), crate::domain::stepup::StepUpRefusal> {
        self.verdict.clone()
    }

    fn requirement(&self) -> &crate::domain::stepup::StepUpRequirement {
        &self.requirement
    }
}

/// The database and the declaration a [`RecordingSecrets`] probe looks for.
pub type RowProbe = (Arc<DBProvider<DbError>>, Uuid);
/// What [`RecordingSecrets::on_delete`] runs.
pub type DeleteHook = Box<dyn Fn() + Send + Sync>;

/// A Secret Manager that keeps plaintext in memory under deterministic
/// references and remembers what it was asked to release.
#[derive(Default)]
pub struct RecordingSecrets {
    pub entries: Mutex<HashMap<String, String>>,
    pub deleted: Mutex<Vec<String>>,
    pub unavailable: std::sync::atomic::AtomicBool,
    pub stores: std::sync::atomic::AtomicUsize,
    /// How long each store takes to answer: a Credential Store that is slow.
    pub store_takes: Mutex<std::time::Duration>,
    /// The next store lands in the store and answers with a failure: the
    /// ambiguous outcome of a network that dropped the response.
    pub lose_next_answer: std::sync::atomic::AtomicBool,
    /// A database and a declaration id: every `delete_secret` then records
    /// whether the declaration row was still there when the release ran.
    pub row_probe: Mutex<Option<RowProbe>>,
    /// What the probe saw at each release, in order.
    pub row_present_at_release: Mutex<Vec<bool>>,
    /// A database the store answers a read through, as the Credential Store
    /// of this process does through its own: every read asks it for a
    /// connection first, which a task that holds a transaction is refused.
    pub beside: Mutex<Option<Arc<DBProvider<DbError>>>>,
    /// A value row written while the next read is answered: the credential an
    /// administrator sets in the middle of somebody else's reads.
    pub written_during_next_read: Mutex<Option<crate::domain::value::ValueDraft>>,
    /// Runs on every `delete_secret`, before it is recorded: what a test uses
    /// to observe the state of the world at the moment an entry is released.
    pub on_delete: Mutex<Option<DeleteHook>>,
}

impl RecordingSecrets {
    /// The references currently held, sorted.
    pub fn held(&self) -> Vec<String> {
        let mut refs: Vec<String> = self
            .entries
            .lock()
            .expect("secrets lock")
            .keys()
            .cloned()
            .collect();
        refs.sort();
        refs
    }

    /// Seed an entry the way a completed store would have left it.
    pub fn seed(&self, reference: &str, plaintext: &str) {
        self.entries
            .lock()
            .expect("secrets lock")
            .insert(reference.to_owned(), plaintext.to_owned());
    }

    /// Make the next store land and lose its answer.
    pub fn lose_next_answer(&self) {
        self.lose_next_answer
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Answer every read through a connection of `db`, the way the Credential
    /// Store of this process answers through its own database.
    pub fn answer_through(&self, db: Arc<DBProvider<DbError>>) {
        *self.beside.lock().expect("secrets lock") = Some(db);
    }

    /// Write `row` while the next read is answered. Needs
    /// [`Self::answer_through`].
    pub fn write_during_next_read(&self, row: crate::domain::value::ValueDraft) {
        *self.written_during_next_read.lock().expect("secrets lock") = Some(row);
    }

    /// Make every operation fail as unavailable from now on.
    pub fn go_down(&self) {
        self.unavailable
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn check(&self) -> Result<(), DomainError> {
        if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable {
                detail: "the fake store is down".to_owned(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl crate::domain::ports::SecretManager for RecordingSecrets {
    fn mint_reference(&self, key: &str, tenant: Uuid) -> String {
        let n = self
            .stores
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("fake-{}-{tenant}-{n}", key.len())
    }

    async fn store_secret(
        &self,
        _key: &str,
        _tenant: Uuid,
        secret_ref: &str,
        plaintext: &Value,
    ) -> Result<(), DomainError> {
        self.check()?;
        let takes = *self.store_takes.lock().expect("store_takes");
        if !takes.is_zero() {
            tokio::time::sleep(takes).await;
        }
        let text = match plaintext {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        self.seed(secret_ref, &text);
        if self
            .lose_next_answer
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(DomainError::Unavailable {
                detail: "the store's answer was lost".to_owned(),
            });
        }
        Ok(())
    }

    async fn resolve_plaintext(
        &self,
        _key: &str,
        _tenant: Uuid,
        secret_ref: &str,
    ) -> Result<SecretString, DomainError> {
        self.check()?;
        let beside = self.beside.lock().expect("secrets lock").clone();
        if let Some(db) = beside {
            // The store's own connection. Asked for inside a transaction it
            // is refused, and the store then cannot answer.
            let conn = db.conn().map_err(|err| DomainError::Unavailable {
                detail: format!("the fake store has no connection: {err}"),
            })?;
            let written = self
                .written_during_next_read
                .lock()
                .expect("secrets lock")
                .take();
            if let Some(row) = written {
                crate::domain::value::ValueRepository::insert(
                    &crate::infra::storage::value_repo::ValueRepo,
                    &conn,
                    &AccessScope::allow_all(),
                    row,
                )
                .await?;
            }
        }
        self.entries
            .lock()
            .expect("secrets lock")
            .get(secret_ref)
            .cloned()
            .map(SecretString::from)
            .ok_or(DomainError::NotFound {
                resource: settings_service_sdk::gts::VALUE_SCHEMA,
            })
    }

    async fn delete_secret(
        &self,
        _key: &str,
        _tenant: Uuid,
        secret_ref: &str,
    ) -> Result<(), DomainError> {
        self.check()?;
        let probe = self.row_probe.lock().expect("secrets lock").clone();
        if let Some((db, id)) = probe {
            let conn = db.conn().expect("connection");
            let scope = AccessScope::allow_all();
            let row = DeclarationRepo
                .find(
                    &conn,
                    &scope,
                    &crate::domain::category::visibility::domain_visibility(&scope),
                    id,
                )
                .await
                .expect("lookup");
            self.row_present_at_release
                .lock()
                .expect("secrets lock")
                .push(row.is_some());
        }
        if let Some(hook) = self.on_delete.lock().expect("secrets lock").as_ref() {
            hook();
        }
        self.entries
            .lock()
            .expect("secrets lock")
            .remove(secret_ref);
        self.deleted
            .lock()
            .expect("secrets lock")
            .push(secret_ref.to_owned());
        Ok(())
    }
}

/// A gate that lets every caller resolve every setting.
pub struct AllowAllGate;

#[async_trait]
impl crate::domain::ports::SecretResolveGate for AllowAllGate {
    async fn may_resolve(
        &self,
        _ctx: &SecurityContext,
        _declaration_id: Uuid,
    ) -> Result<(), DomainError> {
        Ok(())
    }
}

/// A gate that refuses every caller and counts the refusals.
#[derive(Default)]
pub struct DenyAllGate {
    pub asked: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl crate::domain::ports::SecretResolveGate for DenyAllGate {
    async fn may_resolve(
        &self,
        _ctx: &SecurityContext,
        _declaration_id: Uuid,
    ) -> Result<(), DomainError> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(DomainError::Unauthorized {
            resource: settings_service_sdk::gts::VALUE_SCHEMA,
        })
    }
}

// ---------------------------------------------------------------------------
// The REST harness
// ---------------------------------------------------------------------------

/// A policy decision point that allows everything, with no scope constraints.
///
/// The read surface asks with `require_constraints(false)`, so an unconstrained
/// allow yields an unrestricted `AccessScope` — the grant a platform
/// administrator holds. What a test exercises through it is therefore the
/// gear's **own** rules (the subtree check, tenant access, masking), not the
/// policy manager's, which is a different system with its own tests.
struct AllowAll;

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for AllowAll {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<
        authz_resolver_sdk::models::EvaluationResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: true,
            context: authz_resolver_sdk::models::EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<
        authz_resolver_sdk::EvaluationBatchResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// A policy decision point that allows every action but the one that unmasks
/// `pii` values.
///
/// The entitlement is a separate decision from the read, and the interesting
/// caller is the one that holds the read and not the entitlement — an
/// administrator who may see that a setting is configured without seeing
/// personal data in it.
struct AllowButMasked;

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for AllowButMasked {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<
        authz_resolver_sdk::models::EvaluationResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: request.action.name != "read_unmasked",
            context: authz_resolver_sdk::models::EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<
        authz_resolver_sdk::EvaluationBatchResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// A policy decision point that allows every action but reading values.
///
/// The caller it stands for holds the category right and not the settings
/// one — a taxonomy author, say — and so may list the rail but not open any
/// table under it. What such a caller must not receive is a count of what it
/// could not open.
struct AllowButValues;

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for AllowButValues {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<
        authz_resolver_sdk::models::EvaluationResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        let values = request.resource.resource_type == settings_service_sdk::gts::VALUE_SCHEMA;
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: !(values && request.action.name == "read"),
            context: authz_resolver_sdk::models::EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<
        authz_resolver_sdk::EvaluationBatchResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// A policy decision point that allows every action but one: the per-action
/// denial a surface that asks two decisions needs to prove each is asked.
struct DenyAction(&'static str);

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for DenyAction {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<
        authz_resolver_sdk::models::EvaluationResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: request.action.name != self.0,
            context: authz_resolver_sdk::models::EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<
        authz_resolver_sdk::EvaluationBatchResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// A policy decision point that denies everything.
struct DenyAll;

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for DenyAll {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<
        authz_resolver_sdk::models::EvaluationResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: false,
            context: authz_resolver_sdk::models::EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<
        authz_resolver_sdk::EvaluationBatchResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// A policy decision point that cannot be reached: every evaluation fails.
pub struct UnreachablePdp;

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for UnreachablePdp {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<
        authz_resolver_sdk::models::EvaluationResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        Err(toolkit::api::canonical_prelude::CanonicalError::service_unavailable().create())
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<
        authz_resolver_sdk::EvaluationBatchResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// A policy decision point that allows with a native group predicate the
/// enforcer never advertised: the decision arrives and its constraints cannot
/// be compiled.
pub struct UncompilablePdp;

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for UncompilablePdp {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<
        authz_resolver_sdk::models::EvaluationResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        use authz_resolver_sdk::{Constraint, InGroupPredicate, Predicate};
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: true,
            context: authz_resolver_sdk::models::EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::InGroup(InGroupPredicate::new(
                        toolkit_security::pep_properties::RESOURCE_ID,
                        [Uuid::from_u128(1)],
                    ))],
                }],
                ..Default::default()
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<
        authz_resolver_sdk::EvaluationBatchResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// An enforcer over a policy decision point that denies everything.
pub fn denying_enforcer() -> crate::api::authz::PermissionEnforcer {
    crate::api::authz::PermissionEnforcer::over(authz_resolver_sdk::PolicyEnforcer::new(Arc::new(
        DenyAll,
    )))
}

/// An enforcer over a policy decision point that allows everything.
pub fn allowing_enforcer() -> crate::api::authz::PermissionEnforcer {
    crate::api::authz::PermissionEnforcer::over(authz_resolver_sdk::PolicyEnforcer::new(Arc::new(
        AllowAll,
    )))
}

/// A policy decision point that allows everything, with no constraint, and
/// keeps every request it was asked: what a caller asked the enforcer, as the
/// decision point received it.
#[derive(Default)]
pub struct RecordingPdp {
    asked: Mutex<Vec<authz_resolver_sdk::models::EvaluationRequest>>,
}

impl RecordingPdp {
    /// The requests asked since the last call, in the order they were asked.
    pub fn take(&self) -> Vec<authz_resolver_sdk::models::EvaluationRequest> {
        std::mem::take(
            &mut *self
                .asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for RecordingPdp {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<
        authz_resolver_sdk::models::EvaluationResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        self.asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request);
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: true,
            context: authz_resolver_sdk::models::EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<
        authz_resolver_sdk::EvaluationBatchResponse,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// An enforcer over `pdp`.
pub fn enforcer_over(pdp: &Arc<RecordingPdp>) -> crate::api::authz::PermissionEnforcer {
    let pdp: Arc<dyn authz_resolver_sdk::AuthZResolverApi> = pdp.clone();
    crate::api::authz::PermissionEnforcer::over(authz_resolver_sdk::PolicyEnforcer::new(pdp))
}

/// An enforcer over a policy decision point that cannot be reached.
pub fn unreachable_enforcer() -> crate::api::authz::PermissionEnforcer {
    crate::api::authz::PermissionEnforcer::over(authz_resolver_sdk::PolicyEnforcer::new(Arc::new(
        UnreachablePdp,
    )))
}

/// An enforcer whose decision arrives with constraints that cannot be compiled.
pub fn uncompilable_enforcer() -> crate::api::authz::PermissionEnforcer {
    crate::api::authz::PermissionEnforcer::over(authz_resolver_sdk::PolicyEnforcer::new(Arc::new(
        UncompilablePdp,
    )))
}

/// What a request answered with: the status, the decoded body, and the two
/// headers a conditional write needs to follow a read.
pub struct Answer {
    pub status: axum::http::StatusCode,
    pub body: Value,
    /// The response body exactly as sent, for the tests that compare two
    /// answers byte for byte or whose body is not JSON.
    pub raw: String,
    pub etag: Option<String>,
    pub location: Option<String>,
    /// Every response header as text, for the ones a test reads by name —
    /// the RFC 9470 challenge among them.
    pub headers: HashMap<String, String>,
}

/// A directory that lists nobody: every user of a history page reads `unknown`.
struct NobodyDirectory;

#[async_trait]
impl crate::infra::actor_names::ActorDirectory for NobodyDirectory {
    async fn list_users(
        &self,
        _ctx: &SecurityContext,
        _tenant_id: Uuid,
        _query: account_management_sdk::ListUsersQuery,
    ) -> Result<
        toolkit_odata::Page<account_management_sdk::IdpUser>,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        Ok(toolkit_odata::Page::new(
            Vec::new(),
            toolkit_odata::PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit: 200,
            },
        ))
    }
}

/// A hub without Account Management: no directory is there to ask, and a lookup
/// that reached it would be a defect.
pub struct UnavailableDirectory;

#[async_trait]
impl crate::infra::actor_names::ActorDirectory for UnavailableDirectory {
    fn is_available(&self) -> bool {
        false
    }

    async fn list_users(
        &self,
        _ctx: &SecurityContext,
        _tenant_id: Uuid,
        _query: account_management_sdk::ListUsersQuery,
    ) -> Result<
        toolkit_odata::Page<account_management_sdk::IdpUser>,
        toolkit::api::canonical_prelude::CanonicalError,
    > {
        panic!("an unavailable directory is never asked");
    }
}

fn nobody() -> Arc<dyn crate::infra::actor_names::ActorDirectory> {
    Arc::new(NobodyDirectory)
}

/// The gear's read surface, registered exactly as the gear registers it and
/// answering real requests.
///
/// The point of going through the router rather than calling a handler is that
/// the parts only a request exercises are the parts that carry the contract:
/// the query string is parsed by the same extractors, an unsupported `OData`
/// option is refused where a client would meet it, and a refusal is rendered
/// by the error layer into the status code the API promises.
pub struct RestHarness {
    /// The resolution fixtures underneath: the database, the tenant tree and
    /// the seeding helpers.
    pub inner: ResolutionHarness,
    /// Where a secret's plaintext went, for the tests that assert it left the
    /// settings row.
    pub secrets: Arc<RecordingSecrets>,
    /// What the write path published, for the tests that assert the event as
    /// well as the answer.
    pub published: Arc<RecordingPublisher>,
    /// The setting types the declaration admin registered.
    pub registrar: Arc<RecordingRegistrar>,
    /// The registry an answer about a declaration reads the traits of its type
    /// from — not the catalogue the admin judges a type by, so a test can fail
    /// the rendering alone.
    pub types: Arc<MockTypesRegistry>,

    /// The raw view of the database, on a harness built with
    /// [`RestHarness::probed`].
    pub probe: Option<Probe>,
    /// What the enforcement points counted, for the tests that assert a
    /// refusal is — or is not — an authorization denial.
    pub security: Arc<RecordingSecurityMetrics>,
    /// The operations the surface registered, for the tests that read a
    /// route's declaration rather than its answer.
    pub openapi: toolkit::api::OpenApiRegistryImpl,
    /// The activation state half every value and restriction change goes
    /// through: the lock table a test holds a key in.
    pub activation: ActivationRig,
    /// The Recorder behind the activation read, over the harness's database.
    pub recorder: Arc<crate::gear::ConcreteRecorder>,
    router: axum::Router,
}

impl RestHarness {
    /// Build the surface over a fresh database, with every authorization
    /// decision allowed and a step-up assertion that passes.
    pub async fn new() -> Self {
        Self::build(
            Arc::new(AllowAll),
            Arc::new(FixedStepUp::verified()),
            nobody(),
        )
        .await
    }

    /// The same surface with a policy decision point supplied by the test.
    pub async fn with_pdp(pdp: Arc<dyn authz_resolver_sdk::AuthZResolverApi>) -> Self {
        Self::build(pdp, Arc::new(FixedStepUp::verified()), nobody()).await
    }

    /// The same surface with a directory the test scripts, for the history
    /// tests that read actor names.
    pub async fn with_directory(
        directory: Arc<dyn crate::infra::actor_names::ActorDirectory>,
    ) -> Self {
        Self::build(
            Arc::new(AllowAll),
            Arc::new(FixedStepUp::verified()),
            directory,
        )
        .await
    }

    /// The same surface whose declaration admin cannot reach the type
    /// registry: every answer that needs a type's schema or traits is the
    /// validator being unavailable.
    pub async fn with_unavailable_registry() -> Self {
        Self::build_with(
            Arc::new(AllowAll),
            Arc::new(FixedStepUp::verified()),
            FakeSource {
                unavailable: true,
                ..resolution_catalogue()
            },
        )
        .await
    }

    /// The same surface whose declaration admin asks the types registry
    /// about a value type, so the adapter over the registry is part of what a
    /// request exercises — as it is in the gear — and not the hand-built
    /// catalogue standing in for both.
    pub async fn with_registry(registry: RegistryTypes) -> Self {
        Self::build_with(
            Arc::new(AllowAll),
            Arc::new(FixedStepUp::verified()),
            registry,
        )
        .await
    }

    /// The same surface with every authorization decision denied, for the
    /// tests that assert the gate rather than what is behind it.
    pub async fn denying() -> Self {
        Self::build(
            Arc::new(DenyAll),
            Arc::new(FixedStepUp::verified()),
            nobody(),
        )
        .await
    }

    /// The same surface with one action denied and every other allowed.
    pub async fn denying_action(action: &'static str) -> Self {
        Self::build(
            Arc::new(DenyAction(action)),
            Arc::new(FixedStepUp::verified()),
            nobody(),
        )
        .await
    }

    /// The same surface for a caller that may read but may not see `pii`
    /// values unmasked.
    pub async fn without_pii_entitlement() -> Self {
        Self::build(
            Arc::new(AllowButMasked),
            Arc::new(FixedStepUp::verified()),
            nobody(),
        )
        .await
    }

    /// The masked-caller surface over a scripted directory.
    pub async fn without_pii_entitlement_with_directory(
        directory: Arc<dyn crate::infra::actor_names::ActorDirectory>,
    ) -> Self {
        Self::build(
            Arc::new(AllowButMasked),
            Arc::new(FixedStepUp::verified()),
            directory,
        )
        .await
    }

    /// The same surface over a database that stores what the schema refuses.
    pub async fn ignoring_checks() -> Self {
        Self::build_over(
            ResolutionHarness::ignoring_checks().await,
            None,
            Arc::new(AllowAll),
            Arc::new(FixedStepUp::verified()),
            resolution_catalogue(),
            nobody(),
        )
    }

    /// The same surface for a caller that may read categories and
    /// declarations but not values.
    pub async fn without_value_read() -> Self {
        Self::build(
            Arc::new(AllowButValues),
            Arc::new(FixedStepUp::verified()),
            nobody(),
        )
        .await
    }

    /// The same surface where the caller's last re-authentication is too old,
    /// for the tests that assert the second gate.
    pub async fn stale_step_up() -> Self {
        Self::build(
            Arc::new(AllowAll),
            Arc::new(FixedStepUp::refusing(
                crate::domain::stepup::StepUpRefusal::Stale,
            )),
            nobody(),
        )
        .await
    }

    async fn build(
        pdp: Arc<dyn authz_resolver_sdk::AuthZResolverApi>,
        step_up: Arc<dyn crate::domain::stepup::StepUpVerifier>,
        directory: Arc<dyn crate::infra::actor_names::ActorDirectory>,
    ) -> Self {
        Self::build_over(
            ResolutionHarness::new().await,
            None,
            pdp,
            step_up,
            resolution_catalogue(),
            directory,
        )
    }

    /// The same surface over a database that records every statement, for the
    /// tests that pin how many a read makes.
    pub async fn recorded() -> (Self, QueryRecorder) {
        let (inner, recorder) = ResolutionHarness::recorded().await;
        let harness = Self::build_over(
            inner,
            None,
            Arc::new(AllowAll),
            Arc::new(FixedStepUp::verified()),
            resolution_catalogue(),
            nobody(),
        );
        (harness, recorder)
    }

    async fn build_with(
        pdp: Arc<dyn authz_resolver_sdk::AuthZResolverApi>,
        step_up: Arc<dyn crate::domain::stepup::StepUpVerifier>,
        admin_catalogue: impl SchemaSource + 'static,
    ) -> Self {
        Self::build_over(
            ResolutionHarness::new().await,
            None,
            pdp,
            step_up,
            admin_catalogue,
            nobody(),
        )
    }

    /// The same surface over a file-backed database a test can also read and
    /// rewrite raw, through [`RestHarness::probe_query`] and
    /// [`RestHarness::probe_exec`].
    pub async fn probed() -> Self {
        Self::probed_with_directory(nobody()).await
    }

    /// The probed surface with a directory the test scripts.
    pub async fn probed_with_directory(
        directory: Arc<dyn crate::infra::actor_names::ActorDirectory>,
    ) -> Self {
        let (inner, probe) = ResolutionHarness::probed().await;
        Self::build_over(
            inner,
            Some(probe),
            Arc::new(AllowAll),
            Arc::new(FixedStepUp::verified()),
            resolution_catalogue(),
            directory,
        )
    }

    /// A raw query against the probed database. An error — a column that
    /// does not exist yet — is the caller's to read as an absence.
    pub async fn probe_query(
        &self,
        sql: &str,
    ) -> Result<Vec<sea_orm::QueryResult>, sea_orm::DbErr> {
        use sea_orm::ConnectionTrait as _;
        let probe = self.probe.as_ref().expect("a probed harness");
        probe
            .raw
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                sql.to_owned(),
            ))
            .await
    }

    /// A raw statement against the probed database.
    pub async fn probe_exec(&self, sql: &str) {
        use sea_orm::ConnectionTrait as _;
        let probe = self.probe.as_ref().expect("a probed harness");
        probe
            .raw
            .execute_unprepared(sql)
            .await
            .expect("the probe statement applies");
    }

    fn build_over(
        inner: ResolutionHarness,
        probe: Option<Probe>,
        pdp: Arc<dyn authz_resolver_sdk::AuthZResolverApi>,
        step_up: Arc<dyn crate::domain::stepup::StepUpVerifier>,
        admin_catalogue: impl SchemaSource + 'static,
        directory: Arc<dyn crate::infra::actor_names::ActorDirectory>,
    ) -> Self {
        *inner.hierarchy.connection_guard.lock().expect("lock") = Some(Arc::clone(&inner.db));
        let enforcer = Arc::new(crate::api::authz::PermissionEnforcer::over(
            authz_resolver_sdk::PolicyEnforcer::new(pdp),
        ));
        let openapi = toolkit::api::OpenApiRegistryImpl::new();
        let search = Arc::new(crate::domain::search::service::SearchService::new(
            crate::infra::storage::search_repo::SearchRepo::new(inner.db.db().backend()),
        ));
        let categories = Arc::new(crate::domain::category::CategoryService::new(
            crate::infra::storage::category_repo::CategoryRepo,
            crate::infra::storage::audit_store::AuditStore::default(),
        ));
        let router = crate::api::rest::routes::register_routes(
            axum::Router::new(),
            &openapi,
            categories,
            Arc::clone(&inner.resolver),
            Arc::clone(&inner.db),
            Arc::clone(&enforcer),
        );
        let names = Arc::new(
            crate::infra::actor_names::ActorNameResolver::with_directory(
                directory,
                Arc::new(crate::domain::ports::NoActorNameMetrics),
            ),
        );
        let router = crate::api::rest::setting_routes::register_routes(
            router,
            &openapi,
            Arc::clone(&inner.resolver),
            Arc::clone(&inner.db),
            Arc::clone(&enforcer),
            names,
        );
        let router = crate::api::rest::search_routes::register_routes(
            router,
            &openapi,
            search,
            Arc::clone(&inner.resolver),
            Arc::clone(&inner.db),
            Arc::clone(&enforcer),
        );
        let recorder = Arc::new(
            crate::domain::activation::ActivationRecorder::new(
                Arc::clone(&inner.db),
                crate::infra::storage::activation_repo::ActivationRepo,
                crate::infra::storage::audit_store::AuditStore::default(),
                Arc::new(crate::domain::activation::NoNotifyMetrics),
            )
            .with_hierarchy(Arc::clone(inner.resolver.hierarchy())),
        );
        let router = crate::api::rest::activation_routes::register_routes(
            router,
            &openapi,
            Arc::clone(&inner.resolver),
            Arc::clone(&recorder),
            Arc::clone(&enforcer),
        );
        let secrets = Arc::new(RecordingSecrets::default());
        let activation = activation_rig(
            &inner,
            &secrets,
            Arc::new(AllowAllGate),
            Duration::from_millis(80),
        );
        let access = Arc::new(
            crate::domain::access::AccessService::new(
                crate::infra::storage::declaration_repo::DeclarationRepo,
                crate::infra::storage::access_repo::AccessRepo,
                crate::infra::storage::audit_store::AuditStore::default(),
                Arc::clone(&inner.hierarchy) as Arc<dyn TenantHierarchy>,
                Arc::new(FixedScope(inner.tree.root)) as Arc<dyn PlatformScope>,
                Arc::clone(&inner.cache),
            )
            .with_locks(
                Arc::clone(&activation.locks) as Arc<dyn crate::domain::activation::KeyLocks>
            ),
        );
        let router = crate::api::rest::access_routes::register_routes(
            router,
            &openapi,
            access,
            Arc::clone(&inner.db),
            Arc::clone(&enforcer),
        );
        // The declaration surface. The types registry is the SDK's own double:
        // an answer only asks it for a type's traits, and a type it does not
        // have degrades to an empty trait set rather than failing the answer.
        let types = Arc::new(MockTypesRegistry::new());
        let declarations = Arc::new(crate::domain::declaration::DeclarationService::new(
            crate::infra::storage::declaration_repo::DeclarationRepo,
            Arc::new(RegistryTypes::new(hub_over(&types))),
        ));
        let step_up_for_writes = Arc::clone(&step_up);
        let registrar = Arc::new(RecordingRegistrar::default());
        // The admin releases through the very store the harness exposes —
        // the one the activation rig above hashes from too.
        let admin = Arc::new(crate::domain::declaration::DeclarationAdmin::new(
            crate::infra::storage::declaration_repo::DeclarationRepo,
            crate::infra::storage::category_repo::CategoryRepo,
            crate::infra::storage::value_repo::ValueRepo,
            Arc::new(crate::infra::type_validator::GtsTypeValidator::new(
                admin_catalogue,
            )),
            Arc::clone(&registrar) as Arc<dyn crate::domain::contribution::SettingTypeRegistrar>,
            step_up,
            crate::infra::storage::audit_store::AuditStore::default(),
            Arc::clone(&inner.cache),
            crate::infra::storage::pending_secret_repo::PendingSecretRepo,
            Arc::clone(&secrets) as Arc<dyn crate::domain::ports::SecretManager>,
            Arc::new(crate::domain::ports::NoMetrics),
            crate::infra::storage::activation_repo::ActivationRepo,
        ));
        let router = crate::api::rest::declaration_routes::register_routes(
            router,
            &openapi,
            declarations,
            admin,
            Arc::clone(&inner.resolver),
            Arc::clone(&inner.db),
            Arc::clone(&enforcer),
        );
        // The write surface. Every port behind it is doubled except the
        // repositories and the audit store, which run for real against the
        // same database the reads use.
        let published = Arc::new(RecordingPublisher::default());
        let coordinator = write_coordinator_with(
            &inner,
            Arc::clone(&secrets),
            Arc::clone(&published),
            step_up_for_writes,
            Some(activation.wiring.clone()),
        );
        let router = crate::api::rest::value_routes::register_routes(
            router,
            &openapi,
            coordinator,
            enforcer,
        );
        // The security-metrics port beside the enforcer, for every handler.
        let security = Arc::new(RecordingSecurityMetrics::default());
        let router = router.layer(axum::Extension(
            Arc::clone(&security) as Arc<dyn crate::domain::ports::SecurityMetrics>
        ));
        Self {
            inner,
            secrets,
            published,
            registrar,
            types,
            probe,
            security,
            openapi,
            activation,
            recorder,
            router,
        }
    }

    /// Send a `GET` as the given tenant's administrator and answer with the
    /// status and the decoded body.
    pub async fn get(&self, uri: &str, caller: Uuid) -> (axum::http::StatusCode, Value) {
        let answer = self.send("GET", uri, None, None, caller).await;
        (answer.status, answer.body)
    }

    /// Send any request: a method, a URI, an optional JSON body and an
    /// optional `If-Match`, as the given tenant's administrator.
    pub async fn send(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        if_match: Option<&str>,
        caller: Uuid,
    ) -> Answer {
        self.send_as(method, uri, body, if_match, context_for(caller))
            .await
    }

    /// The same, as a caller the test builds itself — a service principal, for
    /// the rules that turn on there being a person behind the request.
    pub async fn send_as(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        if_match: Option<&str>,
        caller: SecurityContext,
    ) -> Answer {
        let body = body.map(|json| serde_json::to_vec(&json).expect("serializes"));
        self.dispatch(
            method,
            uri,
            body,
            if_match,
            caller,
            Some("application/json"),
            None,
        )
        .await
    }

    /// The same as `send`, carrying the given `x-request-id`: what an audit
    /// record and a log line must echo.
    pub async fn send_with_request_id(
        &self,
        method: &str,
        uri: &str,
        if_match: Option<&str>,
        caller: Uuid,
        request_id: &str,
    ) -> Answer {
        self.dispatch(
            method,
            uri,
            None,
            if_match,
            context_for(caller),
            None,
            Some(request_id),
        )
        .await
    }

    /// The same, with the body sent as the exact text given — for a request
    /// whose literal spelling is the point, such as a number a double cannot
    /// hold, which a `serde_json::Value` would already have rounded.
    pub async fn send_text(
        &self,
        method: &str,
        uri: &str,
        body: &str,
        if_match: Option<&str>,
        caller: Uuid,
    ) -> Answer {
        self.dispatch(
            method,
            uri,
            Some(body.as_bytes().to_vec()),
            if_match,
            context_for(caller),
            Some("application/json"),
            None,
        )
        .await
    }

    /// The same, with the body's exact text and the `Content-Type` the test
    /// names — `None` sends none — for the requests whose framing is the point.
    pub async fn send_with_content_type(
        &self,
        method: &str,
        uri: &str,
        body: &str,
        content_type: Option<&str>,
        caller: Uuid,
    ) -> Answer {
        self.dispatch(
            method,
            uri,
            Some(body.as_bytes().to_vec()),
            None,
            context_for(caller),
            content_type,
            None,
        )
        .await
    }

    /// One request through the router; the framing headers (`Content-Type`, `x-request-id`)
    /// are each optional, whence the argument count.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch(
        &self,
        method: &str,
        uri: &str,
        body: Option<Vec<u8>>,
        if_match: Option<&str>,
        caller: SecurityContext,
        content_type: Option<&str>,
        request_id: Option<&str>,
    ) -> Answer {
        use tower::ServiceExt as _;
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        if body.is_some()
            && let Some(content_type) = content_type
        {
            builder = builder.header("content-type", content_type);
        }
        if let Some(tag) = if_match {
            builder = builder.header("if-match", tag);
        }
        if let Some(request_id) = request_id {
            builder = builder.header("x-request-id", request_id);
        }
        let payload = body.map_or_else(axum::body::Body::empty, axum::body::Body::from);
        let mut request = builder.body(payload).expect("a well-formed request");
        request.extensions_mut().insert(caller);
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status();
        let etag = response
            .headers()
            .get(axum::http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let location = response
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let headers: HashMap<String, String> = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.as_str().to_owned(), v.to_owned()))
            })
            .collect();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("a bounded body");
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Answer {
            status,
            body,
            raw,
            etag,
            location,
            headers,
        }
    }

    /// Record an access restriction for a `(setting, tenant)` pair, the way an
    /// ancestor's administrator would.
    pub async fn restrict(
        &self,
        declaration_id: Uuid,
        tenant: Uuid,
        access: crate::domain::access::TenantAccess,
    ) {
        use crate::domain::access::AccessRepository as _;
        let conn = self.inner.db.conn().expect("connection");
        crate::infra::storage::access_repo::AccessRepo
            .upsert(
                &conn,
                &AccessScope::allow_all(),
                crate::domain::access::RestrictionDraft {
                    declaration_id,
                    tenant_id: tenant,
                    access,
                    set_by: "an ancestor's administrator".to_owned(),
                    set_by_tenant: None,
                },
                None,
            )
            .await
            .expect("restriction");
    }

    /// The items of a paginated answer, or an empty list when the body is a
    /// problem document.
    pub async fn items(&self, uri: &str, caller: Uuid) -> Vec<Value> {
        let (_, body) = self.get(uri, caller).await;
        body.get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }
}

/// The write coordinator over a harness's database.
///
/// Every port behind it is doubled except the repositories and the audit
/// store, which run for real against the same database the reads use.
pub fn write_coordinator(
    inner: &ResolutionHarness,
    secrets: Arc<RecordingSecrets>,
    published: Arc<RecordingPublisher>,
    step_up: Arc<dyn crate::domain::stepup::StepUpVerifier>,
) -> Arc<crate::infra::value_writes::WriteCoordinator> {
    write_coordinator_with(inner, secrets, published, step_up, None)
}

/// [`write_coordinator`] with consumer activation bound, when given.
pub fn write_coordinator_with(
    inner: &ResolutionHarness,
    secrets: Arc<RecordingSecrets>,
    published: Arc<RecordingPublisher>,
    step_up: Arc<dyn crate::domain::stepup::StepUpVerifier>,
    activation: Option<crate::infra::value_writes::ActivationWiring>,
) -> Arc<crate::infra::value_writes::WriteCoordinator> {
    let writer = Arc::new(crate::domain::writes::ValueWriter::new(
        crate::infra::storage::value_repo::ValueRepo,
        Arc::clone(&inner.resolver),
        Arc::new(crate::infra::type_validator::GtsTypeValidator::new(
            resolution_catalogue(),
        )),
        crate::infra::storage::audit_store::AuditStore::default(),
        step_up,
        secrets as Arc<dyn crate::domain::ports::SecretManager>,
        crate::infra::storage::pending_secret_repo::PendingSecretRepo,
        published as Arc<dyn crate::domain::ports::ChangePublisher>,
        Arc::new(crate::domain::ports::NoMetrics),
    ));
    let coordinator = crate::infra::value_writes::WriteCoordinator::new(
        Arc::clone(&inner.db),
        writer,
        crate::infra::storage::audit_store::AuditStore::default(),
    );
    Arc::new(match activation {
        Some(wiring) => coordinator.with_activation(wiring),
        None => coordinator,
    })
}

/// An interactive administrator of one tenant.
///
/// The subject is derived from the tenant rather than drawn fresh, so the same
/// administrator is recognisable across requests — which is what a single-use
/// token staged by one request and claimed by the next depends on.
pub fn context_for(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v5(&Uuid::NAMESPACE_OID, tenant.as_bytes()))
        .subject_tenant_id(tenant)
        .subject_type(crate::domain::stepup::USER_SUBJECT_TYPE)
        .build()
        .expect("context")
}

/// A service principal of one tenant: no person behind it, so a declaration
/// that requires a recent re-authentication has nobody to ask.
pub fn service_context_for(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v5(&Uuid::NAMESPACE_DNS, tenant.as_bytes()))
        .subject_tenant_id(tenant)
        .subject_type("gts.cf.core.security.subject_service.v1~")
        .build()
        .expect("context")
}

// ---------------------------------------------------------------------------
// Recording doubles of the metrics ports: what the production code reports,
// as static labels and numbers, in order.
// ---------------------------------------------------------------------------

/// Records what the lifecycle passes publish, in order.
#[derive(Default)]
pub struct RecordingLifecycleMetrics {
    pub review: Mutex<Vec<(&'static str, u64)>>,
    pub retention: Mutex<Vec<(&'static str, u64)>>,
    pub up: Mutex<Vec<bool>>,
    pub declarations: Mutex<Vec<(&'static str, &'static str, u64)>>,
    pub values: Mutex<Vec<(&'static str, &'static str, u64)>>,
}

impl crate::domain::ports::LifecycleMetrics for RecordingLifecycleMetrics {
    fn needs_review(&self, source: DeclarationSource, count: u64) {
        self.review
            .lock()
            .expect("lock")
            .push((source.as_str(), count));
    }

    fn retention_pass(&self, result: RetentionResult, pruned: u64) {
        self.retention
            .lock()
            .expect("lock")
            .push((result.as_str(), pruned));
    }

    fn service_up(&self, up: bool) {
        self.up.lock().expect("lock").push(up);
    }

    fn declarations(&self, source: DeclarationSource, status: DeclarationStatus, count: u64) {
        self.declarations
            .lock()
            .expect("lock")
            .push((source.as_str(), status.as_str(), count));
    }

    fn values(&self, scope_class: ScopeClass, scope_kind: ScopeKind, count: u64) {
        self.values
            .lock()
            .expect("lock")
            .push((scope_class.as_str(), scope_kind.as_str(), count));
    }
}

/// Records what the write path counts, in order.
#[derive(Default)]
pub struct RecordingWriteMetrics {
    pub writes: Mutex<Vec<&'static str>>,
    pub step_ups: Mutex<Vec<(StepUpOperation, &'static str)>>,
    pub changes: Mutex<Vec<(&'static str, &'static str)>>,
    /// The `result` of every purge release count, in order.
    pub purge_releases: Mutex<Vec<&'static str>>,
}

impl crate::domain::ports::WriteMetrics for RecordingWriteMetrics {
    fn value_write(&self, outcome: Outcome) {
        self.writes.lock().expect("lock").push(outcome.as_str());
    }

    fn step_up(&self, operation: StepUpOperation, result: StepUpResult) {
        self.step_ups
            .lock()
            .expect("lock")
            .push((operation, result.as_str()));
    }

    fn purge_released(&self) {
        self.purge_releases.lock().expect("lock").push("ok");
    }

    fn purge_release_failed(&self) {
        self.purge_releases.lock().expect("lock").push("failed");
    }

    fn change(&self, change_type: ChangeType, outcome: Outcome) {
        self.changes
            .lock()
            .expect("lock")
            .push((change_type.as_str(), outcome.as_str()));
    }
}

impl RecordingWriteMetrics {
    pub fn writes(&self) -> Vec<&'static str> {
        self.writes.lock().expect("lock").clone()
    }

    /// Every step-up count as its `(operation, result)` labels, in order.
    pub fn step_ups(&self) -> Vec<(&'static str, &'static str)> {
        self.step_ups
            .lock()
            .expect("lock")
            .iter()
            .map(|(operation, result)| (operation.label(), *result))
            .collect()
    }

    /// The step-up counts of one operation, in order.
    pub fn step_ups_of(&self, operation: StepUpOperation) -> Vec<&'static str> {
        self.step_ups
            .lock()
            .expect("lock")
            .iter()
            .filter(|(op, _)| *op == operation)
            .map(|(_, result)| *result)
            .collect()
    }

    pub fn changes(&self) -> Vec<(&'static str, &'static str)> {
        self.changes.lock().expect("lock").clone()
    }
}

/// Records what the reader boundary reports, in order.
#[derive(Default)]
pub struct RecordingReadMetrics {
    pub lookups: Mutex<Vec<(&'static str, &'static str)>>,
    pub reads: Mutex<Vec<(&'static str, &'static str, f64)>>,
    pub failures: Mutex<Vec<&'static str>>,
}

impl crate::domain::ports::ReadMetrics for RecordingReadMetrics {
    fn lookup(&self, result: LookupResult, scope_class: ScopeClass) {
        self.lookups
            .lock()
            .expect("lock")
            .push((result.as_str(), scope_class.as_str()));
    }

    fn read(&self, source: ReadSource, scope_class: ScopeClass, seconds: f64) {
        self.reads
            .lock()
            .expect("lock")
            .push((source.as_str(), scope_class.as_str(), seconds));
    }

    fn resolve_failure(&self, reason: ResolveFailure) {
        self.failures.lock().expect("lock").push(reason.as_str());
    }
}

impl RecordingReadMetrics {
    pub fn lookups(&self) -> Vec<(&'static str, &'static str)> {
        self.lookups.lock().expect("lock").clone()
    }

    pub fn reads(&self) -> Vec<(&'static str, &'static str, f64)> {
        self.reads.lock().expect("lock").clone()
    }

    pub fn failures(&self) -> Vec<&'static str> {
        self.failures.lock().expect("lock").clone()
    }

    /// Nothing was recorded at all: no lookup, no duration, no failure.
    pub fn is_silent(&self) -> bool {
        self.lookups().is_empty() && self.reads().is_empty() && self.failures().is_empty()
    }
}

/// Records what the enforcement points, the secret path and the audit sink
/// count, in order.
#[derive(Default)]
pub struct RecordingSecurityMetrics {
    pub denials: Mutex<Vec<(&'static str, &'static str)>>,
    pub secret_uses: Mutex<Vec<&'static str>>,
    pub audit_events: Mutex<Vec<&'static str>>,
}

impl crate::domain::ports::SecurityMetrics for RecordingSecurityMetrics {
    fn authz_denial(&self, operation: Operation, reason: AuthzReason) {
        self.denials
            .lock()
            .expect("lock")
            .push((operation.as_str(), reason.as_str()));
    }

    fn secret_use(&self, result: SecretUseResult) {
        self.secret_uses.lock().expect("lock").push(result.as_str());
    }

    fn audit_event(&self, kind: AuditKind) {
        self.audit_events.lock().expect("lock").push(kind.as_str());
    }
}

impl RecordingSecurityMetrics {
    pub fn denials(&self) -> Vec<(&'static str, &'static str)> {
        self.denials.lock().expect("lock").clone()
    }

    pub fn secret_uses(&self) -> Vec<&'static str> {
        self.secret_uses.lock().expect("lock").clone()
    }

    pub fn audit_events(&self) -> Vec<&'static str> {
        self.audit_events.lock().expect("lock").clone()
    }
}

/// A database that holds no schema at all: every statement against a table
/// fails, standing in for a store that cannot answer.
pub async fn schemaless_provider() -> Arc<DBProvider<DbError>> {
    Arc::new(DBProvider::new(
        connect_db(
            "sqlite::memory:",
            ConnectOpts {
                max_conns: Some(1),
                min_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("an empty database"),
    ))
}

/// One exported data point: its labels, sorted by name, and its value — a
/// counter's sum, a gauge's last value, a histogram's observation count.
pub type ExportedPoint = (Vec<(String, String)>, u64);

/// A meter over a local provider whose in-memory exporter hands back what
/// the OpenTelemetry bindings recorded: their instrument names, labels and
/// histogram boundaries, which the recording doubles of the ports never see.
pub struct ExportedMetrics {
    provider: SdkMeterProvider,
    exporter: InMemoryMetricExporter,
}

impl ExportedMetrics {
    pub fn new() -> Self {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        Self { provider, exporter }
    }

    /// The meter a binding is built on.
    pub fn meter(&self) -> opentelemetry::metrics::Meter {
        self.provider.meter("settings-service")
    }

    /// Make this the process's meter provider, so what the gear's own
    /// bindings record on `opentelemetry::global::meter` is exported here.
    /// Process-wide: for a test that drives the gear as the runtime does.
    pub fn install_global(&self) {
        opentelemetry::global::set_meter_provider(self.provider.clone());
    }

    /// The name of every histogram that recorded anything, sorted.
    pub fn histogram_names(&self) -> Vec<String> {
        self.provider.force_flush().expect("the provider flushes");
        let exported = self
            .exporter
            .get_finished_metrics()
            .expect("the exporter reads");
        let mut names: Vec<String> = exported
            .last()
            .into_iter()
            .flat_map(ResourceMetrics::scope_metrics)
            .flat_map(ScopeMetrics::metrics)
            .filter(|metric| {
                matches!(
                    metric.data(),
                    AggregatedMetrics::F64(MetricData::Histogram(_))
                        | AggregatedMetrics::U64(MetricData::Histogram(_))
                        | AggregatedMetrics::I64(MetricData::Histogram(_))
                )
            })
            .map(|metric| metric.name().to_owned())
            .collect();
        names.sort();
        names
    }

    /// Every point of the instrument `name`, sorted by labels; empty when
    /// nothing was recorded under that name.
    pub fn points(&self, name: &str) -> Vec<ExportedPoint> {
        let mut points: Vec<ExportedPoint> = self
            .read(name, |data| match data {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => sum
                    .data_points()
                    .map(|p| (labels(p.attributes()), p.value()))
                    .collect(),
                AggregatedMetrics::U64(MetricData::Gauge(gauge)) => gauge
                    .data_points()
                    .map(|p| (labels(p.attributes()), p.value()))
                    .collect(),
                AggregatedMetrics::F64(MetricData::Histogram(histogram)) => histogram
                    .data_points()
                    .map(|p| (labels(p.attributes()), p.count()))
                    .collect(),
                _ => panic!("`{name}` is not an instrument kind the bindings use"),
            })
            .unwrap_or_default();
        points.sort();
        points
    }

    /// The bucket boundaries of the histogram `name`, from its first point.
    pub fn boundaries(&self, name: &str) -> Vec<f64> {
        self.read(name, |data| match data {
            AggregatedMetrics::F64(MetricData::Histogram(histogram)) => histogram
                .data_points()
                .next()
                .map(|p| p.bounds().collect())
                .unwrap_or_default(),
            _ => panic!("`{name}` is not a histogram"),
        })
        .unwrap_or_default()
    }

    fn read<T>(&self, name: &str, read: impl FnOnce(&AggregatedMetrics) -> T) -> Option<T> {
        self.provider.force_flush().expect("the provider flushes");
        let exported = self
            .exporter
            .get_finished_metrics()
            .expect("the exporter reads");
        // The last export carries the cumulative state of every instrument.
        exported
            .last()
            .into_iter()
            .flat_map(ResourceMetrics::scope_metrics)
            .flat_map(ScopeMetrics::metrics)
            .find(|metric| metric.name() == name)
            .map(|metric| read(metric.data()))
    }
}

fn labels<'a>(
    attributes: impl Iterator<Item = &'a opentelemetry::KeyValue>,
) -> Vec<(String, String)> {
    let mut labels: Vec<(String, String)> = attributes
        .map(|kv| (kv.key.as_str().to_owned(), kv.value.as_str().into_owned()))
        .collect();
    labels.sort();
    labels
}

// ---------------------------------------------------------------------------
// Consumer activation
// ---------------------------------------------------------------------------

/// What the registration read decision answers.
#[derive(Clone)]
pub enum ReadAnswer {
    /// Allowed, with the administrative domains this visibility names.
    Allow(crate::domain::category::DomainVisibility),
    /// A denial from the policy decision point.
    Deny,
    /// No decision could be had.
    Down,
}

/// A registration read decision that answers what the test says.
pub struct FakeReadGate {
    answer: Mutex<ReadAnswer>,
    /// How many times the decision was asked.
    pub asked: std::sync::atomic::AtomicUsize,
}

impl FakeReadGate {
    /// A gate that allows everything.
    pub fn allowing() -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(ReadAnswer::Allow(
                crate::domain::category::DomainVisibility::Unrestricted,
            )),
            asked: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Answer `answer` from now on.
    pub fn answer(&self, answer: ReadAnswer) {
        *self.answer.lock().expect("gate lock") = answer;
    }
}

#[async_trait]
impl crate::domain::activation::ReadGate for FakeReadGate {
    async fn read_visibility(
        &self,
        _ctx: &SecurityContext,
    ) -> Result<crate::domain::category::DomainVisibility, DomainError> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.answer.lock().expect("gate lock").clone() {
            ReadAnswer::Allow(visibility) => Ok(visibility),
            ReadAnswer::Deny => Err(DomainError::Unauthorized {
                resource: settings_service_sdk::gts::VALUE_SCHEMA,
            }),
            ReadAnswer::Down => Err(DomainError::Unavailable {
                detail: "the authorization service could not decide".to_owned(),
            }),
        }
    }
}

/// The activation state half over a harness: the doubles a test reaches into
/// and the wiring a coordinator takes.
pub struct ActivationRig {
    /// What the coordinator takes.
    pub wiring: crate::infra::value_writes::ActivationWiring,
    /// The in-process lock table.
    pub locks: Arc<crate::domain::activation::testing::InProcessLocks>,
    /// The registration read decision.
    pub gate: Arc<FakeReadGate>,
}

/// The state half of consumer activation over a harness, with a lock table
/// whose waits give up after `budget`.
pub fn activation_rig(
    inner: &ResolutionHarness,
    secrets: &Arc<RecordingSecrets>,
    secret_gate: Arc<dyn crate::domain::ports::SecretResolveGate>,
    budget: Duration,
) -> ActivationRig {
    let locks = crate::domain::activation::testing::InProcessLocks::with_budget(budget);
    let gate = FakeReadGate::allowing();
    let manager = Arc::new(crate::domain::activation::SubscriptionManager::new(
        Arc::clone(&inner.resolver),
        crate::infra::storage::activation_repo::ActivationRepo,
        Arc::clone(&gate) as Arc<dyn crate::domain::activation::ReadGate>,
        Arc::new(crate::domain::activation::NoNotifyMetrics),
    ));
    let publisher = Arc::new(crate::domain::activation::ActivationPublisher::new(
        Arc::clone(&inner.resolver),
        crate::infra::storage::activation_repo::ActivationRepo,
    ));
    let plaintext: Arc<dyn crate::domain::activation::PlaintextFetcher> =
        Arc::new(crate::infra::service_plaintext::ServicePlaintext::new(
            Arc::clone(secrets) as Arc<dyn crate::domain::ports::SecretManager>,
            secret_gate,
            Arc::clone(&inner.db),
            crate::infra::storage::audit_store::AuditStore::default(),
        ));
    ActivationRig {
        wiring: crate::infra::value_writes::ActivationWiring {
            manager,
            publisher,
            locks: Arc::clone(&locks) as Arc<dyn crate::domain::activation::KeyLocks>,
            plaintext,
        },
        locks,
        gate,
    }
}

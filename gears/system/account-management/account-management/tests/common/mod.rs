//! Shared seed / read helpers for the AM real-DB integration suite.
//!
//! Every helper drives `SecureORM` `ActiveModel.insert(...)` /
//! `SecureDeleteExt` against an `Arc<AmDbProvider>`. No raw SQL, no
//! `Statement`, no `DbBackend` — the tests target the production
//! `secure-`shaped surface end-to-end.
//!
//! Two backends are wired:
//!
//! * `setup_sqlite` — in-memory `SQLite`, always available. `SQLite`
//!   enforces foreign keys there, but the migration set declares none
//!   for `tenants` and `tenant_closure`, so anomalous shapes (orphans,
//!   cycles, dangling closure rows) are reachable via plain `SecureORM`
//!   inserts without DDL acrobatics.
//! * [`pg::bring_up_postgres`] — real Postgres via `testcontainers`,
//!   gated behind `#[cfg(feature = "integration")]`. The Postgres schema
//!   enforces FKs, the `ux_tenants_single_root` partial unique index,
//!   and `ck_tenants_root_depth`, so seeding deliberately-broken
//!   shapes requires the DDL-bypass helpers in [`pg`]. The auxiliary
//!   `sea_orm::DatabaseConnection` exposed by [`pg::PgHarness`] is
//!   the only place `execute_unprepared(...)` runs — purely for
//!   one-time DROP CONSTRAINT / DROP INDEX statements that the FKs
//!   would otherwise block. All data-side seeding still goes through
//!   the same `SecureORM` helpers above.

#![allow(
    dead_code,
    clippy::expect_used,
    clippy::unwrap_used,
    // The E2E harness section below docks doc-comments that mention
    // identifiers like `OData`, `Router::oneshot`, `MetadataService`,
    // `IdpUser`, etc. — the strict markdown linter wants every such
    // mention back-ticked. The doc text is human-targeted, not a
    // public-API reference; allow the broader doc style here.
    clippy::doc_markdown,
    clippy::too_many_arguments,
    clippy::items_after_statements,
    clippy::struct_field_names,
    clippy::needless_pass_by_value,
    clippy::duration_suboptimal_units,
    clippy::double_must_use,
    clippy::module_name_repetitions,
    unused_macros,
)]

#[macro_use]
pub mod deletion_record;
#[macro_use]
pub mod directory;
pub mod driver_log;
#[path = "../../src/test_support/event_lines.rs"]
pub mod event_lines;
pub mod grant_authority;
#[macro_use]
pub mod group_deletion;
#[macro_use]
pub mod membership;
#[macro_use]
pub mod orphans;
#[macro_use]
pub mod reader;
pub mod resolver;
pub mod rest;
#[macro_use]
pub mod user_retirement;

pub mod provisioning_claim;

use std::sync::Arc;
use toolkit_gts::gts_id;

use anyhow::Result;
use sea_orm::{ActiveValue, ColumnTrait, Condition, EntityTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use time::OffsetDateTime;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::outbox::Outbox;
use toolkit_db::secure::{SecureEntityExt, secure_insert};
use toolkit_db::{ConnectOpts, Db, connect_db};
use toolkit_security::AccessScope;
use uuid::Uuid;

use account_management::Migrator;
use account_management::infra::storage::entity::{am_leases, tenant_closure, tenants};
use account_management::infra::storage::repo_impl::{AmDbProvider, TenantRepoImpl};

/// Status code constants matching `domain::tenant::model::TenantStatus`'s
/// canonical SMALLINT mapping. Hard-coded here so tests assert against
/// the wire shape without taking a runtime dep on the enum.
pub const PROVISIONING: i16 = 0;
pub const ACTIVE: i16 = 1;
pub const SUSPENDED: i16 = 2;
pub const DELETED: i16 = 3;

/// PEP-bypass scope used by every seed and every operation —
/// matches the donor's `integrity_integration.rs` harness convention.
#[must_use]
pub fn allow_all() -> AccessScope {
    AccessScope::allow_all()
}

// ---------------------------------------------------------------------
// PEP test fixture
// ---------------------------------------------------------------------
//
// The metadata + tenant service surfaces now PEP-gate every call
// through `PolicyEnforcer::access_scope_with`. Service-level
// integration tests build an `ActorAuthZResolver` that always
// permits and emits an `InTenantSubtree` constraint rooted at the
// `subject_tenant_id` carried on the caller's `SecurityContext`.
// Mirrors the lib-internal `domain::tenant::test_support::auth::MockAuthZResolver`
// — duplicated here because `#[cfg(test)]` items in the lib crate
// are not reachable from the integration-test compilation unit.

use async_trait::async_trait;
use authz_resolver_sdk::constraints::{Constraint, InTenantSubtreePredicate, Predicate};
use authz_resolver_sdk::models::{
    Capability, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};

/// Permissive PDP fake that emits a single
/// [`InTenantSubtree`](toolkit_security::ScopeFilter::in_tenant_subtree)
/// predicate rooted at the caller's `subject.properties["tenant_id"]`.
/// AM services call `access_scope_with(... require_constraints(true))`
/// so an empty-constraint response would fail closed; the subtree
/// clamp keeps every seeded tenant visible because tests act inside
/// the root they seeded.
struct PermitWithSubtreeResolver;

#[async_trait]
impl AuthZResolverApi for PermitWithSubtreeResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let root_str = request
            .subject
            .properties
            .get("tenant_id")
            .and_then(serde_json::Value::as_str)
            .expect(
                "PermitWithSubtreeResolver: ctx is missing subject_tenant_id; \
                 use `ctx_for(root)` to build the SecurityContext",
            );
        let root = Uuid::parse_str(root_str).expect("subject_tenant_id must be a Uuid");
        // Emit TWO alternative constraints, OR'd together at the
        // secure-orm boundary. Each constraint carries a single
        // `InTenantSubtree` predicate keyed on a different property
        // so the compiled scope clamps every AM entity:
        //
        // * `tenant_metadata` (`tenant_col = "tenant_id"`) resolves
        //   the `OWNER_TENANT_ID` constraint.
        // * `tenants` (`resource_col = "id"`, `no_owner`) and
        //   `conversion_requests` (via `conversion_repo_scope`)
        //   resolve the `RESOURCE_ID` constraint.
        //
        // Constraint resolution is fail-closed at the FILTER level:
        // if a constraint's filter references a column the entity
        // does not declare, that constraint resolves to `None` and is
        // dropped. The OR-of-constraints semantics means the other
        // surviving constraint still clamps the read — exactly what
        // the production PDP returns when policies emit alternative
        // access paths.
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![
                    Constraint {
                        predicates: vec![Predicate::InTenantSubtree(
                            InTenantSubtreePredicate::new(pep_properties::OWNER_TENANT_ID, root),
                        )],
                    },
                    Constraint {
                        predicates: vec![Predicate::InTenantSubtree(
                            InTenantSubtreePredicate::new(pep_properties::RESOURCE_ID, root),
                        )],
                    },
                ],
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Build a production-shaped [`PolicyEnforcer`] with the
/// [`Capability::TenantHierarchy`] advertised so the PDP returns the
/// native `InTenantSubtree` predicate. Used by metadata + tenant
/// service integration tests.
///
/// Permits **every** action. Tests that need to prove a specific action
/// is required must use [`enforcer_allowing`] instead — with this
/// enforcer a missing per-verb permission is indistinguishable from a
/// granted one.
#[must_use]
pub fn mock_enforcer() -> PolicyEnforcer {
    PolicyEnforcer::new(mock_policy()).with_capabilities(vec![Capability::TenantHierarchy])
}

/// The policy behind [`mock_enforcer`].
#[must_use]
pub fn mock_policy() -> Arc<dyn AuthZResolverApi> {
    Arc::new(PermitWithSubtreeResolver)
}

/// Action-aware PDP fake: permits only the actions in `allowed`, denying
/// everything else with `decision: false`.
///
/// [`PermitWithSubtreeResolver`] ignores `request.action` entirely, so a
/// surface whose authorization vocabulary is per-verb (rather than a
/// read/write/delete triad) has no way to show under it that each verb
/// consults its own permission. On the allow path this emits the same
/// two `InTenantSubtree` constraints, so a permitted call behaves
/// exactly as it does under `mock_enforcer` and the only variable under
/// test is the action check.
struct ActionAwareResolver {
    allowed: Vec<String>,
}

#[async_trait]
impl AuthZResolverApi for ActionAwareResolver {
    async fn evaluate(
        &self,
        ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        if !self.allowed.contains(&request.action.name) {
            return Ok(EvaluationResponse {
                decision: false,
                context: EvaluationResponseContext {
                    constraints: Vec::new(),
                    deny_reason: Some(authz_resolver_sdk::models::DenyReason {
                        error_code: "permission_denied".to_owned(),
                        details: Some(format!(
                            "action '{}' not granted (allowed: {:?})",
                            request.action.name, self.allowed
                        )),
                    }),
                },
            });
        }
        PermitWithSubtreeResolver.evaluate(ctx, request).await
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// [`PolicyEnforcer`] that permits only `actions`, denying every other
/// verb. Used to probe that each action in a per-verb vocabulary is
/// independently required.
#[must_use]
pub fn enforcer_allowing(actions: &[&str]) -> PolicyEnforcer {
    let authz: Arc<dyn AuthZResolverApi> = Arc::new(ActionAwareResolver {
        allowed: actions.iter().map(|a| (*a).to_owned()).collect(),
    });
    PolicyEnforcer::new(authz).with_capabilities(vec![Capability::TenantHierarchy])
}

/// Build a [`SecurityContext`] whose `subject_tenant_id` matches the
/// supplied `root`. The `mock_enforcer` returns an
/// `InTenantSubtree(root = subject_tenant_id)` predicate, so every
/// tenant in `root`'s closure subtree is visible under the compiled
/// scope.
///
/// `subject_id` is fixed at `0xCAFE` — sufficient for tests that
/// exercise behavior independent of audit-actor identity. Tests that
/// assert audit-trail invariants (`requested_by != approved_by`,
/// distinct cancel/reject initiator) MUST use
/// [`ctx_for_with_subject`] with two different subject ids.
#[must_use]
pub fn ctx_for(root: Uuid) -> SecurityContext {
    ctx_for_with_subject(root, Uuid::from_u128(0xCAFE))
}

/// Variant of [`ctx_for`] with a caller-supplied `subject_id`. Use
/// when a test needs distinct actors on opposite sides of a
/// dual-consent flow so the resulting `requested_by` / `approved_by`
/// audit columns can be asserted as different uuids.
#[must_use]
pub fn ctx_for_with_subject(root: Uuid, subject_id: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(subject_id)
        .subject_tenant_id(root)
        .build()
        .expect("ctx")
}

/// Bring-up output: an isolated `SQLite` DB with the AM
/// migration set applied, plus the production-shaped
/// `(provider, repo)` pair wired on top.
pub struct Harness {
    pub repo: Arc<TenantRepoImpl>,
    pub provider: Arc<AmDbProvider>,
    /// See [`groups::idle_outbox`].
    pub outbox: Arc<Outbox>,
}

/// Spin up a fresh in-memory `SQLite`, run migrations, and return
/// the production-shaped `(provider, repo)` pair.
///
/// `ConnectOpts::default()` would use the production `max_conns: 10`
/// pool. With a `sqlite::memory:` DSN every connection in the pool
/// is a **separate private in-memory database**, so migrations
/// applied through one connection are invisible to handlers reading
/// from another — REST integration tests then pass or fail based on
/// which pool slot the request lands in. Pin `max_conns: 1` so the
/// whole test shares a single in-memory database. Mirrors the
/// `tr_plugin::tests::setup` pattern.
pub async fn setup_sqlite() -> Result<Harness> {
    let opts = ConnectOpts {
        max_conns: Some(1),
        ..ConnectOpts::default()
    };
    migrated(connect_db("sqlite::memory:", opts).await?).await
}

/// Like [`setup_sqlite`], but in a file under `dir` that every pooled
/// connection opens on its own. For tests with writers that meet.
pub async fn setup_sqlite_file(dir: &tempfile::TempDir) -> Result<Harness> {
    migrated(connect_db(&sqlite_file(dir), ConnectOpts::default()).await?).await
}

/// The DSN of the file of [`setup_sqlite_file`].
pub fn sqlite_file(dir: &tempfile::TempDir) -> String {
    format!("sqlite://{}?mode=rwc", dir.path().join("am.db").display())
}

/// Like [`setup_sqlite_file`], with the `transaction_mode` that
/// `config/e2e-local.yaml` and `config/quickstart.yaml` give the gear.
pub async fn setup_sqlite_file_immediate(dir: &tempfile::TempDir) -> Result<Harness> {
    let dsn = format!(
        "sqlite://{}?mode=rwc&transaction_mode=immediate",
        dir.path().join("am.db").display()
    );
    migrated(connect_db(&dsn, ConnectOpts::default()).await?).await
}

/// A pool of its own with at most this many connections.
pub async fn pool(dsn: &str, connections: u32) -> Arc<AmDbProvider> {
    let opts = ConnectOpts {
        max_conns: Some(connections),
        ..ConnectOpts::default()
    };
    let db = connect_db(dsn, opts).await.expect("connect");
    Arc::new(AmDbProvider::new(db))
}

async fn migrated(db: Db) -> Result<Harness> {
    run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let outbox = groups::idle_outbox(db.clone()).await?;
    let provider: Arc<AmDbProvider> = Arc::new(AmDbProvider::new(db));
    Ok(Harness {
        repo: Arc::new(TenantRepoImpl::new(Arc::clone(&provider))),
        provider,
        outbox,
    })
}

/// Insert a single tenant row, bypassing the create-tenant saga.
/// Used to seed deliberately-broken states no production happy-path
/// could produce on its own. Mirrors the donor's `common::insert_tenant`.
///
/// The `tenant_type_uuid` is left as [`Uuid::nil`] — fixtures that
/// drive code paths through the types-registry should use
/// [`insert_tenant_typed`] instead.
pub async fn insert_tenant(
    provider: &Arc<AmDbProvider>,
    id: Uuid,
    parent_id: Option<Uuid>,
    name: &str,
    status: i16,
    self_managed: bool,
    depth: i32,
) -> Result<()> {
    insert_tenant_with_type(
        provider,
        id,
        parent_id,
        name,
        status,
        self_managed,
        depth,
        Uuid::nil(),
    )
    .await
}

/// Like [`insert_tenant`] but stamps the supplied
/// `tenant_type_uuid`. Used by HTTP-level fixtures that drive
/// `resolve_active_tenant` through a pre-seeded types-registry.
pub async fn insert_tenant_typed(
    provider: &Arc<AmDbProvider>,
    id: Uuid,
    parent_id: Option<Uuid>,
    name: &str,
    status: i16,
    self_managed: bool,
    depth: i32,
) -> Result<()> {
    insert_tenant_with_type(
        provider,
        id,
        parent_id,
        name,
        status,
        self_managed,
        depth,
        harness_tenant_type_uuid(),
    )
    .await
}

async fn insert_tenant_with_type(
    provider: &Arc<AmDbProvider>,
    id: Uuid,
    parent_id: Option<Uuid>,
    name: &str,
    status: i16,
    self_managed: bool,
    depth: i32,
    tenant_type_uuid: Uuid,
) -> Result<()> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let now = OffsetDateTime::now_utc();
    let am = tenants::ActiveModel {
        id: ActiveValue::Set(id),
        parent_id: ActiveValue::Set(parent_id),
        name: ActiveValue::Set(name.to_owned()),
        status: ActiveValue::Set(status),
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
    secure_insert::<tenants::Entity>(am, &allow_all(), &conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(())
}

/// Seed a `Deleted`-status tenant with explicit retention columns so
/// the retention scanner can be driven deterministically without
/// replaying the soft-delete saga. `retention_window_secs = None`
/// exercises the scanner's gear-default fallback; `claimed_by` /
/// `claimed_at` let a test pre-stamp a (possibly stale) worker claim;
/// `terminal_failure_at = Some(_)` parks the row out of the scan.
#[allow(clippy::too_many_arguments)]
pub async fn insert_deleted_tenant(
    provider: &Arc<AmDbProvider>,
    id: Uuid,
    parent_id: Option<Uuid>,
    name: &str,
    depth: i32,
    deleted_at: OffsetDateTime,
    retention_window_secs: Option<i64>,
    claimed_by: Option<Uuid>,
    claimed_at: Option<OffsetDateTime>,
    terminal_failure_at: Option<OffsetDateTime>,
) -> Result<()> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let now = OffsetDateTime::now_utc();
    let am = tenants::ActiveModel {
        id: ActiveValue::Set(id),
        parent_id: ActiveValue::Set(parent_id),
        name: ActiveValue::Set(name.to_owned()),
        status: ActiveValue::Set(DELETED),
        self_managed: ActiveValue::Set(false),
        tenant_type_uuid: ActiveValue::Set(Uuid::nil()),
        depth: ActiveValue::Set(depth),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        deleted_at: ActiveValue::Set(Some(deleted_at)),
        retention_window_secs: ActiveValue::Set(retention_window_secs),
        claimed_by: ActiveValue::Set(claimed_by),
        claimed_at: ActiveValue::Set(claimed_at),
        terminal_failure_at: ActiveValue::Set(terminal_failure_at),
    };
    secure_insert::<tenants::Entity>(am, &allow_all(), &conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(())
}

/// Seed a `Provisioning` tenant with explicit `created_at` and claim /
/// terminal columns so the provisioning-reaper scan
/// (`scan_stuck_provisioning`) can be driven deterministically.
#[allow(clippy::too_many_arguments)]
pub async fn insert_provisioning_tenant(
    provider: &Arc<AmDbProvider>,
    id: Uuid,
    parent_id: Option<Uuid>,
    name: &str,
    depth: i32,
    created_at: OffsetDateTime,
    claimed_by: Option<Uuid>,
    claimed_at: Option<OffsetDateTime>,
    terminal_failure_at: Option<OffsetDateTime>,
) -> Result<()> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let am = tenants::ActiveModel {
        id: ActiveValue::Set(id),
        parent_id: ActiveValue::Set(parent_id),
        name: ActiveValue::Set(name.to_owned()),
        status: ActiveValue::Set(PROVISIONING),
        self_managed: ActiveValue::Set(false),
        tenant_type_uuid: ActiveValue::Set(Uuid::nil()),
        depth: ActiveValue::Set(depth),
        created_at: ActiveValue::Set(created_at),
        updated_at: ActiveValue::Set(created_at),
        deleted_at: ActiveValue::Set(None),
        retention_window_secs: ActiveValue::Set(None),
        claimed_by: ActiveValue::Set(claimed_by),
        claimed_at: ActiveValue::Set(claimed_at),
        terminal_failure_at: ActiveValue::Set(terminal_failure_at),
    };
    secure_insert::<tenants::Entity>(am, &allow_all(), &conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(())
}

/// Insert a single `tenant_closure` row.
pub async fn insert_closure(
    provider: &Arc<AmDbProvider>,
    ancestor_id: Uuid,
    descendant_id: Uuid,
    barrier: i16,
    descendant_status: i16,
) -> Result<()> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let am = tenant_closure::ActiveModel {
        ancestor_id: ActiveValue::Set(ancestor_id),
        descendant_id: ActiveValue::Set(descendant_id),
        barrier: ActiveValue::Set(barrier),
        descendant_status: ActiveValue::Set(descendant_status),
    };
    secure_insert::<tenant_closure::Entity>(am, &allow_all(), &conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(())
}

/// Read one closure row by `(ancestor_id, descendant_id)`.
pub async fn fetch_closure_row(
    provider: &Arc<AmDbProvider>,
    ancestor: Uuid,
    descendant: Uuid,
) -> Result<Option<tenant_closure::Model>> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let allow = allow_all();
    let row = tenant_closure::Entity::find()
        .filter(
            Condition::all()
                .add(tenant_closure::Column::AncestorId.eq(ancestor))
                .add(tenant_closure::Column::DescendantId.eq(descendant)),
        )
        .secure()
        .scope_with(&allow)
        .one(&conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(row)
}

/// Read every closure row whose `descendant_id` matches the argument
/// — used by lifecycle tests to assert status-flip rewrites every
/// row pointing at a tenant.
pub async fn fetch_closure_rows_for_descendant(
    provider: &Arc<AmDbProvider>,
    descendant: Uuid,
) -> Result<Vec<tenant_closure::Model>> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let allow = allow_all();
    let rows = tenant_closure::Entity::find()
        .filter(tenant_closure::Column::DescendantId.eq(descendant))
        .secure()
        .scope_with(&allow)
        .all(&conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(rows)
}

/// Read every closure row referencing `tenant_id` as ancestor or
/// descendant — used by the hard-delete test.
pub async fn fetch_closure_rows_referencing(
    provider: &Arc<AmDbProvider>,
    tenant_id: Uuid,
) -> Result<Vec<tenant_closure::Model>> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let allow = allow_all();
    let rows = tenant_closure::Entity::find()
        .filter(
            Condition::any()
                .add(tenant_closure::Column::AncestorId.eq(tenant_id))
                .add(tenant_closure::Column::DescendantId.eq(tenant_id)),
        )
        .secure()
        .scope_with(&allow)
        .all(&conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(rows)
}

/// Snapshot every `tenants.id` for the closure-only invariant test.
pub async fn fetch_all_tenant_ids(provider: &Arc<AmDbProvider>) -> Result<Vec<Uuid>> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let allow = allow_all();
    let rows = tenants::Entity::find()
        .secure()
        .scope_with(&allow)
        .all(&conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let mut ids: Vec<Uuid> = rows.into_iter().map(|m| m.id).collect();
    ids.sort();
    Ok(ids)
}

/// Snapshot every `tenants` row, sorted by `id`, for tests that need
/// to assert closure-only repair did not mutate any tenant column.
/// Comparing IDs alone would miss a stray UPDATE on `parent_id`,
/// `status`, `depth`, or `self_managed`.
pub async fn fetch_all_tenant_rows(provider: &Arc<AmDbProvider>) -> Result<Vec<tenants::Model>> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let allow = allow_all();
    let mut rows = tenants::Entity::find()
        .secure()
        .scope_with(&allow)
        .all(&conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    rows.sort_by_key(|r| r.id);
    Ok(rows)
}

/// Read one tenant row for direct status assertions.
pub async fn fetch_tenant(
    provider: &Arc<AmDbProvider>,
    id: Uuid,
) -> Result<Option<tenants::Model>> {
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let allow = allow_all();
    let row = tenants::Entity::find()
        .filter(tenants::Column::Id.eq(id))
        .secure()
        .scope_with(&allow)
        .one(&conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(row)
}

/// Stamp `claimed_by` / `claimed_at` directly on a tenant row to
/// simulate the retention-scan claim UPDATE without going through
/// `scan_retention_due`. Used by the `hard_delete_one` integration
/// tests that exercise the in-tx eligibility / claim-fence
/// contracts independently of the scanner SQL.
///
/// # Errors
///
/// Returns an error if the `SecureORM` update fails.
pub async fn stamp_retention_claim(
    provider: &Arc<AmDbProvider>,
    tenant_id: Uuid,
    worker_id: Uuid,
    claimed_at: OffsetDateTime,
) -> Result<()> {
    use sea_orm::sea_query::Expr;
    use toolkit_db::secure::SecureUpdateExt;
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    tenants::Entity::update_many()
        .col_expr(tenants::Column::ClaimedBy, Expr::value(Some(worker_id)))
        .col_expr(tenants::Column::ClaimedAt, Expr::value(Some(claimed_at)))
        .filter(tenants::Column::Id.eq(tenant_id))
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(())
}

/// Insert a synthetic `am_leases` row so the next `LeaseManager::acquire`
/// observes the lease as already held. Returns the synthetic holder
/// UUID so the caller can DELETE the row after the assertion.
///
/// The lease key is fixed to `"hierarchy_integrity"` (the only key
/// in use today — see
/// [`account_management::domain::integrity_check::HIERARCHY_INTEGRITY_KEY`]).
/// `locked_until` is set 1h into the future so the steal path's
/// `WHERE locked_until < NOW()` filter does not pick the row up.
pub async fn pre_populate_gate(provider: &Arc<AmDbProvider>) -> Result<Uuid> {
    let holder = Uuid::new_v4();
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let am = am_leases::ActiveModel {
        key: ActiveValue::Set("hierarchy_integrity".to_owned()),
        locked_by: ActiveValue::Set(Some(holder)),
        locked_until: ActiveValue::Set(
            OffsetDateTime::now_utc() + std::time::Duration::from_secs(3600),
        ),
        attempts: ActiveValue::Set(1),
    };
    secure_insert::<am_leases::Entity>(am, &allow_all(), &conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(holder)
}

/// Release the synthetic lease row — the next operation MUST succeed
/// (the row's `locked_by` is reset to NULL).
///
/// Filters on the holder UUID so we don't accidentally clear a row
/// the test itself didn't seed.
pub async fn release_gate(provider: &Arc<AmDbProvider>, holder: Uuid) -> Result<()> {
    use toolkit_db::secure::SecureDeleteExt;
    let conn = provider
        .conn()
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    let allow = allow_all();
    am_leases::Entity::delete_many()
        .filter(am_leases::Column::LockedBy.eq(holder))
        .secure()
        .scope_with(&allow)
        .exec(&conn)
        .await
        .map_err(|e| anyhow::anyhow!(format!("{e:?}")))?;
    Ok(())
}

/// Negative-control fixture: root + active child, both with their
/// `(id, id)` self-rows + the strict `(root, child)` closure row.
/// Returns `(root_id, child_id)`.
pub async fn seed_clean_two_node_tree(provider: &Arc<AmDbProvider>) -> Result<(Uuid, Uuid)> {
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    insert_tenant(provider, root, None, "root", ACTIVE, false, 0).await?;
    insert_tenant(provider, child, Some(root), "child", ACTIVE, false, 1).await?;
    insert_closure(provider, root, root, 0, ACTIVE).await?;
    insert_closure(provider, child, child, 0, ACTIVE).await?;
    insert_closure(provider, root, child, 0, ACTIVE).await?;
    Ok((root, child))
}

/// Pull the per-category count from a flat
/// `Vec<(IntegrityCategory, Violation)>` returned by
/// `run_integrity_check_for_scope`.
#[must_use]
pub fn count_for(
    violations: &[(
        account_management::domain::tenant::integrity::IntegrityCategory,
        account_management::domain::tenant::integrity::Violation,
    )],
    category: account_management::domain::tenant::integrity::IntegrityCategory,
) -> usize {
    violations.iter().filter(|(c, _)| *c == category).count()
}

/// Pull the per-category `repaired` count out of a `RepairReport`.
#[must_use]
pub fn repaired_count(
    report: &account_management::domain::tenant::integrity::RepairReport,
    cat: account_management::domain::tenant::integrity::IntegrityCategory,
) -> usize {
    report
        .repaired_per_category
        .iter()
        .find(|(c, _)| *c == cat)
        .map_or(0, |(_, n)| *n)
}

/// Pull the per-category `deferred` count out of a `RepairReport`.
#[must_use]
pub fn deferred_count(
    report: &account_management::domain::tenant::integrity::RepairReport,
    cat: account_management::domain::tenant::integrity::IntegrityCategory,
) -> usize {
    report
        .deferred_per_category
        .iter()
        .find(|(c, _)| *c == cat)
        .map_or(0, |(_, n)| *n)
}

// =====================================================================
// E2E HTTP harness — `Router::oneshot` based in-process driver for
// `tests/api_*_test.rs`.
//
// Mirrors `gears/system/resource-group/resource-group/tests/api_rest_test.rs`.
// AM-specific divergences from the RG template:
//
// * Four services to wire (`TenantService`, `MetadataService`,
//   `UserService`, `ConversionService`) vs RG's three.
// * AM uses [`PermitWithSubtreeResolver`] (already defined above) — it
//   emits `InTenantSubtree` predicates, matching the production
//   PDP shape declared in `gear.rs` (`Capability::TenantHierarchy`).
// * Path prefix on every endpoint is `/account-management/v1/...` —
//   the production `/api/` prefix is added by the gateway layer, not
//   by `register_routes`, so the test router does NOT nest under
//   `/api/`.
// =====================================================================

use std::any::Any;

use account_management::api::rest::routes::register_routes;
use account_management::domain::conversion::service::ConversionService;
use account_management::domain::metadata::registry::{
    InheritancePolicy, MetadataSchemaRegistry, StubMetadataSchemaRegistry,
};
use account_management::domain::metadata::repo::MetadataRepo;
use account_management::domain::metadata::service::MetadataService;
use account_management::domain::service_account::service::ServiceAccountService;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::tenant::resource_checker::InertResourceOwnershipChecker;
use account_management::domain::tenant::service::TenantService;
use account_management::domain::tenant_type::inert_tenant_type_checker;
use account_management::domain::user::service::UserService;
use account_management::domain::user_group::deletion::service::UserGroupDeletionService;
use account_management::domain::user_group::membership::service::UserGroupMembershipService;
use account_management::domain::user_group::service::UserGroupService;
use account_management::infra::storage::repo_impl::{
    ConversionRepoImpl, MetadataRepoImpl, PendingDeprovisionRepoImpl,
};
use account_management_sdk::{
    IdpDeprovisionTenantRequest, IdpDeprovisionUserRequest, IdpListServiceAccountsRequest,
    IdpListUsersRequest, IdpPluginClient, IdpProvisionFailure, IdpProvisionResult,
    IdpProvisionServiceAccountRequest, IdpProvisionTenantRequest, IdpProvisionUserRequest,
    IdpRevokeServiceAccountRequest, IdpRotateServiceAccountSecretRequest,
    IdpServiceAccountCredentials, IdpServiceAccountFailure, IdpServiceAccountSummary,
    IdpUpdateUserRequest, IdpUser, IdpUserAttribute, IdpUserDuplicateField, IdpUserFilterField,
    IdpUserOperationFailure,
};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use gts::GtsTypeId;
use http_body_util::BodyExt;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::OperationSpec;
use toolkit_odata::Page;
use utoipa::openapi::RefOr;
use utoipa::openapi::schema::Schema;

// ── No-op OpenAPI registry ───────────────────────────────────────────

/// `OpenApiRegistry` implementation that discards every operation and
/// schema registration. The HTTP-level tests only exercise the runtime
/// router; the `utoipa`-side OpenAPI emission is pinned by the route
/// builder's own unit tests.
pub struct NoopOpenApiRegistry;

impl OpenApiRegistry for NoopOpenApiRegistry {
    fn register_operation(&self, _spec: &OperationSpec) {}

    fn ensure_schema_raw(&self, name: &str, _schemas: Vec<(String, RefOr<Schema>)>) -> String {
        name.to_owned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

// ── In-memory `IdpPluginClient` fake ─────────────────────────────────

/// Stateful in-memory `IdpPluginClient` for integration tests.
///
/// Mirrors the shape of the production
/// `static-idp-plugin::domain::Service`: per-tenant `HashMap<user_id,
/// IdpUser>`, deterministic UUIDv5 ids derived from the username, and
/// a cursor walk over a sorted snapshot. Pre-fix the harness's IdP
/// fake returned `Page::empty(50)` unconditionally and treated every
/// deprovision as success without recording state — so regressions
/// in `create → list → list-with-user_id-filter → delete → list`
/// could ship green. This stateful fake exercises every transition
/// end-to-end.
/// Detects the canonical `$filter = id eq <uuid>` point-lookup shape
/// produced by `ListUsersQuery::with_id`. Local mirror of the
/// equivalent helper in `domain::user::service` — kept in this
/// integration harness so we don't need to leak the production helper.
fn extract_top_level_id_eq(
    filter: Option<&toolkit_odata::filter::FilterNode<IdpUserFilterField>>,
) -> Option<Uuid> {
    use toolkit_odata::filter::{FilterNode, FilterOp, ODataValue};
    match filter? {
        FilterNode::Binary {
            field: IdpUserFilterField::Id,
            op: FilterOp::Eq,
            value: ODataValue::Uuid(u),
        } => Some(*u),
        _ => None,
    }
}

pub struct FakeIdpPlugin {
    users: parking_lot::Mutex<
        std::collections::HashMap<Uuid, std::collections::HashMap<Uuid, IdpUser>>,
    >,
    /// Attributes this provider refuses to write, standing in for a
    /// realm that federates them from a read-only LDAP mapper (or marks
    /// them non-writable in its user-profile config). Empty by default
    /// so every existing test sees a fully-writable provider; opt in via
    /// [`Self::with_locked_attribute`]. A `HashSet` — the natural shape
    /// for a provider's non-writable set, and what the `Hash` bound on
    /// the public SDK enum exists for.
    locked_attributes: std::collections::HashSet<IdpUserAttribute>,
    /// In-memory service accounts per tenant, keyed by the
    /// provider-assigned `client_id`. Stands in for the `IdP`'s client
    /// registry; the fake enforces the same `(tenant_id, name)`
    /// uniqueness obligation the SDK trait places on real adapters, so
    /// the REST tests exercise the collision path honestly.
    accounts: parking_lot::Mutex<std::collections::HashMap<Uuid, Vec<StoredAccount>>>,
}

/// One stored service account in [`FakeIdpPlugin`]. No secret is kept:
/// the fake mints a fresh one per provision / rotate, exactly as a real
/// provider does — there is no read-back path to model.
#[derive(Clone)]
pub struct StoredAccount {
    pub client_id: String,
    pub name: String,
    pub scopes: Vec<String>,
}

impl FakeIdpPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self {
            users: parking_lot::Mutex::new(std::collections::HashMap::new()),
            locked_attributes: std::collections::HashSet::new(),
            accounts: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Mark `attribute` as IdP-managed: `update_user` then refuses any
    /// patch touching it with
    /// [`IdpUserOperationFailure::FieldNotWritable`].
    #[must_use]
    pub fn with_locked_attribute(mut self, attribute: IdpUserAttribute) -> Self {
        self.locked_attributes.insert(attribute);
        self
    }

    /// Every locked attribute the patch tries to write. Checked against
    /// the *touched* fields (`Some(_)`, including an explicit clear) —
    /// refusing a locked attribute does not depend on whether the caller
    /// set or cleared it. Returns the full set (not the first hit) so a
    /// patch touching several locked attributes is refused in one
    /// round-trip, matching the `FieldNotWritable` contract.
    fn locked_attributes_in(
        &self,
        patch: &account_management_sdk::IdpUserPatch,
    ) -> Vec<IdpUserAttribute> {
        [
            (IdpUserAttribute::Username, patch.username.is_some()),
            (IdpUserAttribute::Email, patch.email.is_some()),
            (IdpUserAttribute::DisplayName, patch.display_name.is_some()),
            (IdpUserAttribute::FirstName, patch.first_name.is_some()),
            (IdpUserAttribute::LastName, patch.last_name.is_some()),
        ]
        .into_iter()
        .filter(|(attribute, touched)| *touched && self.locked_attributes.contains(attribute))
        .map(|(attribute, _)| attribute)
        .collect()
    }

    fn build_user(tenant_id: Uuid, req: &IdpProvisionUserRequest) -> IdpUser {
        // Username is the natural key per tenant, so derive the IdP-
        // assigned uuid from `(tenant_id, username)` — repeated calls
        // against the same pair land on the same id (matches a real
        // provider's stable user-uuid-per-tenant guarantee and keeps
        // tests reproducible across runs).
        let namespace = Uuid::new_v5(&Uuid::NAMESPACE_DNS, tenant_id.as_bytes());
        let id = Uuid::new_v5(&namespace, req.payload.username.as_bytes());
        let mut user = IdpUser::new(id, req.payload.username.clone());
        if let Some(email) = req.payload.email.clone() {
            user = user.with_email(email);
        }
        if let Some(display_name) = req.payload.display_name.clone() {
            user = user.with_display_name(display_name);
        }
        user
    }
}

impl Default for FakeIdpPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl IdpPluginClient for FakeIdpPlugin {
    async fn provision_tenant(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpProvisionTenantRequest,
    ) -> Result<IdpProvisionResult, IdpProvisionFailure> {
        Ok(IdpProvisionResult::new(None))
    }

    async fn deprovision_tenant(
        &self,
        _ctx: &SecurityContext,
        _req: &IdpDeprovisionTenantRequest,
    ) -> Result<(), account_management_sdk::IdpDeprovisionFailure> {
        Ok(())
    }

    async fn provision_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpProvisionUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        let tenant_id = req.tenant_context.tenant_id;
        let user = Self::build_user(tenant_id, req);
        self.users
            .lock()
            .entry(tenant_id)
            .or_default()
            .insert(user.id, user.clone());
        Ok(user)
    }

    async fn deprovision_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpDeprovisionUserRequest,
    ) -> Result<(), IdpUserOperationFailure> {
        // Removed vs already-absent collapse to `Ok(())` per the SDK
        // trait contract; AM does not distinguish them on the wire.
        let mut guard = self.users.lock();
        if let Some(scope) = guard.get_mut(&req.tenant_context.tenant_id) {
            scope.remove(&req.user_id);
            if scope.is_empty() {
                guard.remove(&req.tenant_context.tenant_id);
            }
        }
        Ok(())
    }

    async fn update_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpUpdateUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        let tenant_id = req.tenant_context.tenant_id;
        let mut guard = self.users.lock();
        let Some(scope) = guard.get_mut(&tenant_id) else {
            return Err(IdpUserOperationFailure::NotFound {
                detail: format!("user {} not found in tenant {tenant_id}", req.user_id),
            });
        };
        if !scope.contains_key(&req.user_id) {
            return Err(IdpUserOperationFailure::NotFound {
                detail: format!("user {} not found in tenant {tenant_id}", req.user_id),
            });
        }
        // Refuse IdP-managed attributes before the uniqueness check: a
        // locked field cannot be written whatever the new value is, so
        // whether it would also collide is moot.
        let locked = self.locked_attributes_in(&req.patch);
        if !locked.is_empty() {
            let detail = format!(
                "attributes {} are read-only (federated from a read-only mapper)",
                locked
                    .iter()
                    .map(|a| a.as_field_token())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            return Err(IdpUserOperationFailure::FieldNotWritable {
                fields: locked,
                detail,
            });
        }
        // Username uniqueness on rename, checked against OTHER users.
        if let Some(new_username) = &req.patch.username
            && scope
                .iter()
                .any(|(id, u)| *id != req.user_id && &u.username == new_username)
        {
            return Err(IdpUserOperationFailure::DuplicateUser {
                field: IdpUserDuplicateField::Username,
                detail: "username already in use in this tenant scope".to_owned(),
            });
        }
        let Some(user) = scope.get_mut(&req.user_id) else {
            return Err(IdpUserOperationFailure::NotFound {
                detail: format!("user {} not found in tenant {tenant_id}", req.user_id),
            });
        };
        if let Some(username) = &req.patch.username {
            user.username.clone_from(username);
        }
        if let Some(email) = &req.patch.email {
            user.email.clone_from(email);
        }
        if let Some(display_name) = &req.patch.display_name {
            user.display_name.clone_from(display_name);
        }
        if let Some(first_name) = &req.patch.first_name {
            user.first_name.clone_from(first_name);
        }
        if let Some(last_name) = &req.patch.last_name {
            user.last_name.clone_from(last_name);
        }
        // `password` is write-only and never projected; accepted and
        // ignored by the in-memory store.
        Ok(user.clone())
    }

    async fn get_user(
        &self,
        _ctx: &SecurityContext,
        req: &account_management_sdk::IdpGetUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        let tenant_id = req.tenant_context.tenant_id;
        self.users
            .lock()
            .get(&tenant_id)
            .and_then(|scope| scope.get(&req.user_id))
            .cloned()
            .ok_or_else(|| IdpUserOperationFailure::NotFound {
                detail: format!("user {} not found in tenant {tenant_id}", req.user_id),
            })
    }

    async fn list_users(
        &self,
        _ctx: &SecurityContext,
        req: &IdpListUsersRequest,
    ) -> Result<Page<IdpUser>, IdpUserOperationFailure> {
        let mut snapshot: Vec<IdpUser> = {
            let guard = self.users.lock();
            let Some(scope) = guard.get(&req.tenant_context.tenant_id) else {
                return Ok(Page::empty(u64::from(req.pagination.top())));
            };
            // The integration harness only exercises the canonical
            // `$filter = id eq <uuid>` point-lookup shape (via
            // `ListUsersQuery::with_id`); anything else is treated as
            // "no filter, return all".
            match extract_top_level_id_eq(req.filter.as_ref()) {
                Some(uid) => scope.get(&uid).cloned().into_iter().collect(),
                None => scope.values().cloned().collect(),
            }
        };
        // Deterministic order so the offset cursor below is stable.
        snapshot.sort_by_key(|u| u.id);

        let offset: usize = match req.pagination.cursor() {
            None => 0,
            Some(raw) => raw
                .parse::<usize>()
                .map_err(|err| IdpUserOperationFailure::Rejected {
                    detail: format!(
                        "FakeIdpPlugin: cursor must be a non-negative decimal offset \
                         (got {raw:?}): {err}"
                    ),
                })?,
        };
        let total = snapshot.len();
        let top = req.pagination.top() as usize;
        let start = offset.min(total);
        let end = start.saturating_add(top).min(total);
        let items: Vec<IdpUser> = snapshot.drain(start..end).collect();
        let next_cursor = (end < total).then(|| end.to_string());
        let prev_cursor = (start > 0).then(|| start.saturating_sub(top).to_string());
        Ok(Page::new(
            items,
            toolkit_odata::PageInfo {
                next_cursor,
                prev_cursor,
                limit: u64::from(req.pagination.top()),
            },
        ))
    }

    // ---- Service accounts ------------------------------------------

    async fn provision_service_account(
        &self,
        _ctx: &SecurityContext,
        req: &IdpProvisionServiceAccountRequest,
    ) -> Result<IdpServiceAccountCredentials, IdpServiceAccountFailure> {
        let tenant_id = req.tenant_context.tenant_id;
        let mut guard = self.accounts.lock();
        let scope = guard.entry(tenant_id).or_default();
        // The uniqueness obligation the SDK trait places on adapters: a
        // name already live in the tenant is rejected, and the existing
        // account is neither resumed nor revealed. Enforced here so
        // the REST-level collision test exercises a conforming provider.
        if scope.iter().any(|p| p.name == req.name) {
            return Err(IdpServiceAccountFailure::InvalidInput {
                detail: format!("name `{}` is already live in this tenant", req.name),
                field: Some("name".to_owned()),
            });
        }
        // Follows the common `svc-<tenant_id>-<name>` convention purely
        // so fixtures read naturally — nothing in AM parses client ids.
        let client_id = format!("svc-{tenant_id}-{}", req.name);
        scope.push(StoredAccount {
            client_id: client_id.clone(),
            name: req.name.clone(),
            scopes: req.scopes.clone(),
        });
        Ok(fake_credentials(&client_id))
    }

    async fn rotate_service_account_secret(
        &self,
        _ctx: &SecurityContext,
        req: &IdpRotateServiceAccountSecretRequest,
    ) -> Result<IdpServiceAccountCredentials, IdpServiceAccountFailure> {
        let guard = self.accounts.lock();
        // A client id that does not resolve *within this tenant* is
        // `NotFound` — the scoped-address rule; the lookup is inside the
        // tenant's own bucket, so one tenant can never rotate another's
        // account even given its exact client id.
        let exists = guard
            .get(&req.tenant_context.tenant_id)
            .is_some_and(|scope| scope.iter().any(|p| p.client_id == req.client_id));
        if exists {
            Ok(fake_credentials(&req.client_id))
        } else {
            Err(IdpServiceAccountFailure::NotFound {
                detail: format!("client {} not found in tenant", req.client_id),
            })
        }
    }

    async fn revoke_service_account(
        &self,
        _ctx: &SecurityContext,
        req: &IdpRevokeServiceAccountRequest,
    ) -> Result<(), IdpServiceAccountFailure> {
        let mut guard = self.accounts.lock();
        let removed = match guard.get_mut(&req.tenant_context.tenant_id) {
            Some(scope) => {
                let before = scope.len();
                scope.retain(|p| p.client_id != req.client_id);
                let removed = scope.len() != before;
                let now_empty = scope.is_empty();
                if now_empty {
                    guard.remove(&req.tenant_context.tenant_id);
                }
                removed
            }
            None => false,
        };
        if removed {
            Ok(())
        } else {
            // Idempotency by error-mapping: the adapter reports absence
            // 1:1 and AM decides it means success.
            Err(IdpServiceAccountFailure::NotFound {
                detail: format!("client {} not found in tenant", req.client_id),
            })
        }
    }

    async fn list_service_accounts(
        &self,
        _ctx: &SecurityContext,
        req: &IdpListServiceAccountsRequest,
    ) -> Result<Vec<IdpServiceAccountSummary>, IdpServiceAccountFailure> {
        let guard = self.accounts.lock();
        Ok(guard
            .get(&req.tenant_context.tenant_id)
            .map(|scope| {
                scope
                    .iter()
                    .map(|p| {
                        IdpServiceAccountSummary::new(
                            p.client_id.clone(),
                            p.name.clone(),
                            true,
                            p.scopes.clone(),
                        )
                        .with_subject_id(fake_subject_id(&p.client_id))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

/// The `client_secret` every fake provision / rotate mints. Fixed so
/// tests can assert the credential survives the pass-through (while the
/// adapter's error text must not).
pub const FAKE_CLIENT_SECRET: &str = "fake-client-secret";

/// Mint credentials for `client_id`. A real provider returns a fresh
/// secret per call; the fake returns a constant so assertions can name
/// it, and derives `subject_id` from the client id so it is stable
/// across runs.
fn fake_credentials(client_id: &str) -> IdpServiceAccountCredentials {
    IdpServiceAccountCredentials::new(
        client_id.to_owned(),
        secrecy::SecretString::from(FAKE_CLIENT_SECRET.to_owned()),
        "https://idp.test/realms/test/protocol/openid-connect/token".to_owned(),
        fake_subject_id(client_id),
    )
}

fn fake_subject_id(client_id: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, client_id.as_bytes())
}

/// Shared `Arc<dyn IdpPluginClient>` handle for the test router.
#[must_use]
pub fn fake_idp() -> Arc<dyn IdpPluginClient> {
    Arc::new(FakeIdpPlugin::new())
}

/// [`fake_idp`] with `attribute` marked IdP-managed, so any patch
/// touching it is refused with
/// [`IdpUserOperationFailure::FieldNotWritable`].
#[must_use]
pub fn fake_idp_with_locked_attribute(attribute: IdpUserAttribute) -> Arc<dyn IdpPluginClient> {
    Arc::new(FakeIdpPlugin::new().with_locked_attribute(attribute))
}

/// [`fake_idp`] with several attributes marked IdP-managed, standing in
/// for a realm that federates a whole block of profile attributes from a
/// read-only mapper. A patch touching more than one of them is refused
/// once, naming every offender.
#[must_use]
pub fn fake_idp_with_locked_attributes(
    attributes: impl IntoIterator<Item = IdpUserAttribute>,
) -> Arc<dyn IdpPluginClient> {
    let plugin = attributes
        .into_iter()
        .fold(FakeIdpPlugin::new(), FakeIdpPlugin::with_locked_attribute);
    Arc::new(plugin)
}

// ── Inert collaborators (resource checker, types registry) ───────────

/// Resource-ownership checker that always reports zero owned
/// resources, so soft-delete preconditions never trip on
/// `tenant_has_resources`.
#[must_use]
pub fn inert_resource_checker()
-> Arc<dyn account_management::domain::tenant::resource_checker::ResourceOwnershipChecker> {
    Arc::new(InertResourceOwnershipChecker)
}

/// Canonical chained `tenant_type` id used by every E2E tenant fixture.
/// Mirrors the in-source `domain::user::service_tests::TEST_TENANT_TYPE_ID`
/// so the harness lines up byte-for-byte with the canonical AM unit-test
/// shape.
pub const HARNESS_TENANT_TYPE_ID: &str =
    gts_id!("cf.core.am.tenant_type.v1~cf.core.am.customer.v1~");

/// The deterministic UUIDv5 derived from [`HARNESS_TENANT_TYPE_ID`].
/// Used as the `tenant_type_uuid` on every tenant row seeded for HTTP
/// tests so [`types_registry_for_users`] can resolve the chained id
/// without a real catalog.
#[must_use]
pub fn harness_tenant_type_uuid() -> Uuid {
    gts::GtsId::try_new(HARNESS_TENANT_TYPE_ID)
        .expect("HARNESS_TENANT_TYPE_ID is a valid chain")
        .to_uuid()
}

/// `MockTypesRegistry` pre-seeded with the schemas the AM REST
/// surface needs to reach its happy-path branches: the
/// AM user-projection schema (required by
/// `create_user` per the fail-closed GTS validator) and the harness
/// tenant type so `resolve_active_tenant` (which uses
/// `tenant_type_uuid` to compute the chained id) does not fail closed.
#[must_use]
pub fn types_registry_for_users() -> Arc<types_registry_sdk::testing_platform::MockTypesRegistry> {
    use serde_json::json;
    use types_registry_sdk::testing_platform::MockTypesRegistry;

    let registry = MockTypesRegistry::new();
    registry.seed(
        gts_id!("cf.core.am.user.v1~"),
        json!({
            "$id": toolkit_gts::gts_uri!("cf.core.am.user.v1~"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "username"],
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "username": { "type": "string", "minLength": 1, "maxLength": 255 },
                "email": { "type": "string", "format": "email" },
                "display_name": { "type": "string", "minLength": 1, "maxLength": 255 },
            },
        }),
    );
    registry.seed(HARNESS_TENANT_TYPE_ID, json!({ "type": "object" }));
    Arc::new(registry)
}

/// Empty metadata schema registry — every per-schema lookup
/// surfaces [`DomainError::MetadataEntryNotFound`]. Used by tests
/// that pin the unregistered-schema 404 envelope.
#[must_use]
pub fn empty_metadata_registry() -> Arc<dyn MetadataSchemaRegistry> {
    Arc::new(StubMetadataSchemaRegistry::new())
}

/// Metadata schema registry seeded with one
/// `(type_id, InheritancePolicy::OverrideOnly)` pair so writes /
/// reads against a registered schema land cleanly while still
/// distinguishing the "schema unknown" 404 path.
#[must_use]
pub fn metadata_registry_with(
    schemas: Vec<(GtsTypeId, InheritancePolicy)>,
) -> Arc<dyn MetadataSchemaRegistry> {
    Arc::new(StubMetadataSchemaRegistry::with_seed(schemas))
}

/// Canonical "registered" metadata schema id used by the metadata
/// REST tests. The chained shape mirrors the
/// `metadata_integration::SCHEMA_A` fixture in the closure-walk
/// integration suite and conforms to the GTS chain grammar
/// (`vendor.package.namespace.type.vMAJOR[.MINOR]` on each segment).
pub const REGISTERED_METADATA_SCHEMA: &str =
    gts_id!("cf.core.am.tenant_metadata.v1~vendor.app.metadata.feature_flag.v1~");

/// Canonical "unregistered" metadata schema id — same chained shape,
/// but the harness does NOT pre-seed it in [`metadata_registry_with`].
pub const UNREGISTERED_METADATA_SCHEMA: &str =
    gts_id!("cf.core.am.tenant_metadata.v1~vendor.app.metadata.unregistered.v1~");

// ── Router builder ───────────────────────────────────────────────────

/// Tuple of every service handle the test router wires up. Tests that
/// need to drive a service directly outside HTTP (e.g. seed a
/// conversion request and then PATCH it via the router) can grab the
/// matching handle from this struct.
pub struct TestServices {
    pub tenant_service: Arc<TenantService<TenantRepoImpl>>,
    pub metadata_service: Arc<MetadataService>,
    pub user_service: Arc<UserService>,
    pub service_account_service: Arc<ServiceAccountService>,
    pub user_group_service: Arc<UserGroupService>,
    pub user_group_deletion_service: Arc<UserGroupDeletionService>,
    pub user_group_membership_service: Arc<UserGroupMembershipService>,
    pub conversion_service: Arc<ConversionService>,
}

/// Build the four AM domain services using the default fakes
/// ([`fake_idp`], [`inert_resource_checker`], [`empty_metadata_registry`],
/// inert types-registry, [`mock_enforcer`]). Mirrors the production
/// `register_rest` wiring in `gear.rs`.
#[must_use]
pub fn build_services(harness: &Harness) -> TestServices {
    build_services_with(harness, fake_idp(), empty_metadata_registry())
}

/// Same as [`build_services`] but parameterised on the `IdP` plugin
/// and the metadata-schema registry — used by tests that need a
/// pre-seeded schema or a non-default IdP behaviour. Uses
/// [`types_registry_for_users`] so the types-registry resolves the
/// harness tenant-type chain: `create_tenant` now loads the parent's
/// context (`load_tenant_context`), which reverse-resolves the
/// parent's `tenant_type_uuid` — an inert registry would 503 it.
#[must_use]
pub fn build_services_with(
    harness: &Harness,
    idp: Arc<dyn IdpPluginClient>,
    metadata_registry: Arc<dyn MetadataSchemaRegistry>,
) -> TestServices {
    build_services_full(harness, idp, metadata_registry, types_registry_for_users())
}

/// Full variant of [`build_services_with`] that also takes the
/// types-registry. Used by tests that exercise `create_user`
/// (requires the `gts.cf.core.am.user.v1~` schema to be present).
#[must_use]
pub fn build_services_full(
    harness: &Harness,
    idp: Arc<dyn IdpPluginClient>,
    metadata_registry: Arc<dyn MetadataSchemaRegistry>,
    types_registry: Arc<types_registry_sdk::testing_platform::MockTypesRegistry>,
) -> TestServices {
    build_services_full_with_sa_enforcer(
        harness,
        idp,
        metadata_registry,
        types_registry,
        mock_enforcer(),
    )
}

/// [`build_services_full`] with the service-account service's
/// [`PolicyEnforcer`] supplied by the caller, so a test can restrict the
/// granted action set (see [`enforcer_allowing`]) while every other
/// service keeps the permissive [`mock_enforcer`]. Keeping the other
/// services permissive means a denial observed on the service-account
/// surface can only have come from its own PEP gate.
#[must_use]
pub fn build_services_full_with_sa_enforcer(
    harness: &Harness,
    idp: Arc<dyn IdpPluginClient>,
    metadata_registry: Arc<dyn MetadataSchemaRegistry>,
    types_registry: Arc<types_registry_sdk::testing_platform::MockTypesRegistry>,
    sa_enforcer: PolicyEnforcer,
) -> TestServices {
    build_services_with_enforcers(
        harness,
        idp,
        metadata_registry,
        types_registry,
        mock_enforcer(),
        sa_enforcer,
    )
}

/// Default fakes everywhere except the tenant service's enforcer.
#[must_use]
pub fn build_services_with_tenant_enforcer(
    harness: &Harness,
    tenant_enforcer: PolicyEnforcer,
) -> TestServices {
    build_services_with_enforcers(
        harness,
        fake_idp(),
        empty_metadata_registry(),
        types_registry_for_users(),
        tenant_enforcer,
        mock_enforcer(),
    )
}

/// Full variant that also takes the tenant service's enforcer. Every
/// other service keeps `mock_enforcer()` unless `sa_enforcer` says
/// otherwise. Used to prove a listing verb is independently required.
#[must_use]
pub fn build_services_with_enforcers(
    harness: &Harness,
    idp: Arc<dyn IdpPluginClient>,
    metadata_registry: Arc<dyn MetadataSchemaRegistry>,
    types_registry: Arc<types_registry_sdk::testing_platform::MockTypesRegistry>,
    tenant_enforcer: PolicyEnforcer,
    sa_enforcer: PolicyEnforcer,
) -> TestServices {
    use account_management::config::AccountManagementConfig;

    let cfg = AccountManagementConfig::default();

    let tenant_service = Arc::new(
        TenantService::new(
            Arc::clone(&harness.repo),
            Arc::clone(&idp),
            inert_resource_checker(),
            inert_tenant_type_checker(),
            tenant_enforcer,
            cfg,
        )
        .with_types_registry(
            Arc::clone(&types_registry) as _,
            Arc::clone(&types_registry) as _,
        ),
    );

    let deletions =
        PendingDeprovisionRepoImpl::new(Arc::clone(&harness.provider), Arc::clone(&harness.outbox));
    let user_service = Arc::new(UserService::new(
        Arc::clone(&harness.repo) as Arc<dyn TenantRepo>,
        Arc::clone(&idp),
        Arc::clone(&types_registry) as _,
        mock_enforcer(),
        Arc::new(deletions),
    ));

    let service_account_service = Arc::new(ServiceAccountService::new(
        Arc::clone(&harness.repo) as Arc<dyn TenantRepo>,
        Arc::clone(&idp),
        Arc::clone(&types_registry) as _,
        sa_enforcer,
    ));

    let metadata_repo: Arc<dyn MetadataRepo> =
        Arc::new(MetadataRepoImpl::new(Arc::clone(&harness.provider)));
    let metadata_service = Arc::new(MetadataService::new(
        metadata_repo,
        Arc::clone(&harness.repo) as Arc<dyn TenantRepo>,
        metadata_registry,
        mock_enforcer(),
    ));

    let conversion_repo: Arc<dyn account_management::domain::conversion::repo::ConversionRepo> =
        Arc::new(ConversionRepoImpl::new(Arc::clone(&harness.provider)));
    let conversion_service = Arc::new(ConversionService::new(
        conversion_repo,
        Arc::clone(&harness.repo) as Arc<dyn TenantRepo>,
        inert_tenant_type_checker(),
        mock_enforcer(),
        std::time::Duration::from_secs(7 * 24 * 60 * 60),
        std::time::Duration::from_secs(7 * 24 * 60 * 60),
    ));

    TestServices {
        tenant_service,
        metadata_service,
        user_service,
        service_account_service,
        user_group_service: groups::service(harness, mock_enforcer()),
        user_group_deletion_service: group_deletion::service_without_grants(harness),
        user_group_membership_service: membership::service_without_grants(harness, idp),
        conversion_service,
    }
}

/// Default fakes everywhere except the user-group service's enforcer.
#[must_use]
pub fn build_services_with_group_enforcer(
    harness: &Harness,
    enforcer: PolicyEnforcer,
) -> TestServices {
    TestServices {
        user_group_service: groups::service(harness, enforcer),
        ..build_services(harness)
    }
}

/// Default fakes in a deployment that does not use the user groups of AM.
#[must_use]
pub fn build_services_with_groups_off(harness: &Harness) -> TestServices {
    TestServices {
        user_group_service: groups::service_with_switch(harness, mock_enforcer(), false),
        ..build_services(harness)
    }
}

/// Build a full router with default fakes. Equivalent to
/// `build_test_router_with(harness, fake_idp(), empty_metadata_registry())`.
#[must_use]
pub fn build_test_router(services: &TestServices) -> Router {
    router_with(services, &NoopOpenApiRegistry)
}

/// The router, with its operations registered in `openapi`.
#[must_use]
pub fn router_with(services: &TestServices, openapi: &dyn OpenApiRegistry) -> Router {
    register_routes(
        Router::new(),
        openapi,
        Arc::clone(&services.tenant_service),
        Arc::clone(&services.metadata_service),
        Arc::clone(&services.user_service),
        Arc::clone(&services.service_account_service),
        Arc::clone(&services.user_group_service),
        Arc::clone(&services.user_group_deletion_service),
        Arc::clone(&services.user_group_membership_service),
        Arc::clone(&services.conversion_service),
    )
}

// ── User groups ──────────────────────────────────────────────────────

pub mod groups {
    //! The user-group repository, service and outbox for tests.

    use std::sync::Arc;
    use std::time::Duration;

    use account_management::config::ListingConfig;
    use account_management::domain::error::DomainError;
    use account_management::domain::tenant::TenantRepo;
    use account_management::domain::user_group::audit::AuditLine;
    use account_management::domain::user_group::model::{
        GroupName, NewUserGroup, UserGroupModel, UserGroupPatch, UserGroupState,
    };
    use account_management::domain::user_group::replay::Written;
    use account_management::domain::user_group::repo::{ChangeRecord, UserGroupRepo};
    use account_management::domain::user_group::service::UserGroupService;
    use account_management::infra::storage::entity::{
        user_group_memberships, user_group_removals, user_groups,
    };
    use account_management::infra::storage::repo_impl::{AmDbProvider, UserGroupRepoImpl};
    use account_management::infra::user_group::outbox::{
        self, AUDIT_PARTITIONS, AUDIT_QUEUE, OUTBOX_TABLE_PREFIX,
    };
    use account_management_sdk::UserGroup;
    use async_trait::async_trait;
    use authz_resolver_sdk::constraints::{Constraint, EqPredicate, Predicate};
    use authz_resolver_sdk::models::{
        EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
    };
    use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
    use sea_orm::{ActiveValue, EntityTrait};
    use time::OffsetDateTime;
    use tokio::sync::mpsc;
    use toolkit_canonical_errors::CanonicalError;
    use toolkit_db::Db;
    use toolkit_db::outbox::{
        LeasedMessageHandler, MessageResult, Outbox, OutboxError, OutboxHandle, OutboxMessage,
        Partitions,
    };
    use toolkit_db::secure::{SecureEntityExt, secure_insert, secure_insert_many};
    use toolkit_odata::{ODataQuery, Page};
    use toolkit_security::{AccessScope, PlatformSecurityContext, pep_properties};
    use uuid::Uuid;

    use super::{Harness, ctx_for};

    /// `raw` as the name of a group.
    #[track_caller]
    pub fn group_name(raw: &str) -> GroupName {
        GroupName::normalize(raw).expect("a valid name")
    }

    /// The outbox without a running pipeline: it takes events, and they stay
    /// in its tables until [`EventCollector`] reads them.
    pub async fn idle_outbox(db: Db) -> Result<Arc<Outbox>, OutboxError> {
        let pipeline = outbox::start(db).await?;
        let outbox = Arc::clone(pipeline.outbox());
        pipeline.stop().await;
        Ok(outbox)
    }

    /// A deployment that uses the user groups of AM.
    #[must_use]
    pub fn service(harness: &Harness, enforcer: PolicyEnforcer) -> Arc<UserGroupService> {
        service_with_switch(harness, enforcer, true)
    }

    /// `enabled` is `user_groups.enabled` of the configuration.
    #[must_use]
    pub fn service_with_switch(
        harness: &Harness,
        enforcer: PolicyEnforcer,
        enabled: bool,
    ) -> Arc<UserGroupService> {
        let groups =
            UserGroupRepoImpl::new(Arc::clone(&harness.provider), Arc::clone(&harness.outbox));
        Arc::new(UserGroupService::new(
            Arc::clone(&harness.repo) as Arc<dyn TenantRepo>,
            Arc::new(groups),
            enforcer,
            ListingConfig::default().max_top,
            enabled,
        ))
    }

    /// Grants every action with the same constraints. They are alternatives.
    pub struct Granted(Vec<Constraint>);

    impl Granted {
        #[must_use]
        pub fn policy(constraints: Vec<Constraint>) -> Arc<dyn AuthZResolverApi> {
            Arc::new(Self(constraints))
        }

        #[must_use]
        pub fn enforcer(constraints: Vec<Constraint>) -> PolicyEnforcer {
            PolicyEnforcer::new(Self::policy(constraints))
        }
    }

    /// Grants single actions on single resource types, each with its own
    /// constraints, and nothing else.
    #[derive(Default)]
    pub struct Rights(Vec<(&'static str, &'static str, Vec<Constraint>)>);

    impl Rights {
        #[must_use]
        pub fn with(
            mut self,
            resource_type: &'static str,
            action: &'static str,
            constraints: Vec<Constraint>,
        ) -> Self {
            self.0.push((resource_type, action, constraints));
            self
        }

        #[must_use]
        pub fn enforcer(self) -> PolicyEnforcer {
            let policy: Arc<dyn AuthZResolverApi> = Arc::new(self);
            PolicyEnforcer::new(policy)
        }
    }

    #[async_trait]
    impl AuthZResolverApi for Rights {
        async fn evaluate(
            &self,
            _ctx: PlatformSecurityContext,
            request: EvaluationRequest,
        ) -> Result<EvaluationResponse, CanonicalError> {
            let right = self.0.iter().find(|(resource_type, action, _)| {
                request.resource.resource_type == *resource_type && request.action.name == *action
            });
            Ok(EvaluationResponse {
                decision: right.is_some(),
                context: EvaluationResponseContext {
                    constraints: right.map(|right| right.2.clone()).unwrap_or_default(),
                    deny_reason: None,
                },
            })
        }

        async fn evaluate_batch(
            &self,
            ctx: PlatformSecurityContext,
            req: authz_resolver_sdk::EvaluationBatchRequest,
        ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
            authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
        }
    }

    /// The tenant itself, for resource types whose id is that of the tenant.
    #[must_use]
    pub fn this_tenant(tenant: Uuid) -> Constraint {
        let id = EqPredicate::new(pep_properties::RESOURCE_ID, tenant);
        Constraint {
            predicates: vec![Predicate::Eq(id)],
        }
    }

    #[must_use]
    pub fn whole_tenant(tenant: Uuid) -> Constraint {
        let owner = EqPredicate::new(pep_properties::OWNER_TENANT_ID, tenant);
        Constraint {
            predicates: vec![Predicate::Eq(owner)],
        }
    }

    #[must_use]
    pub fn one_group(tenant: Uuid, group: Uuid) -> Constraint {
        let mut constraint = whole_tenant(tenant);
        let group = EqPredicate::new(pep_properties::RESOURCE_ID, group);
        constraint.predicates.push(Predicate::Eq(group));
        constraint
    }

    #[async_trait]
    impl AuthZResolverApi for Granted {
        async fn evaluate(
            &self,
            _ctx: PlatformSecurityContext,
            _request: EvaluationRequest,
        ) -> Result<EvaluationResponse, CanonicalError> {
            Ok(EvaluationResponse {
                decision: true,
                context: EvaluationResponseContext {
                    constraints: self.0.clone(),
                    deny_reason: None,
                },
            })
        }

        async fn evaluate_batch(
            &self,
            ctx: PlatformSecurityContext,
            req: authz_resolver_sdk::EvaluationBatchRequest,
        ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
            authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
        }
    }

    /// Store a link past every check.
    pub async fn insert_membership(
        provider: &AmDbProvider,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
    ) {
        let link = user_group_memberships::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            group_id: ActiveValue::Set(group_id),
            user_id: ActiveValue::Set(user_id),
        };
        let conn = provider.conn().expect("conn");
        secure_insert::<user_group_memberships::Entity>(link, &AccessScope::allow_all(), &conn)
            .await
            .expect("insert a membership");
    }

    /// Store this many active groups of the tenant with all of these users in
    /// them, past every check. Returns the ids in their order.
    pub async fn insert_groups(
        provider: &AmDbProvider,
        tenant_id: Uuid,
        groups: usize,
        users: &[Uuid],
    ) -> Vec<Uuid> {
        let ids: Vec<_> = (0..groups).map(|_| Uuid::new_v4()).collect();
        let groups = ids.iter().map(|id| StoredGroup {
            tenant_id,
            id: *id,
            name: id.to_string(),
            state: UserGroupState::Active,
            members: users.to_vec(),
        });
        insert_stored_groups(provider, groups.collect()).await;
        super::sorted(ids)
    }

    /// A group as it is in the database. Several groups of a tenant can have one
    /// name here, although AM does not allow that.
    pub struct StoredGroup {
        pub tenant_id: Uuid,
        pub id: Uuid,
        pub name: String,
        pub state: UserGroupState,
        pub members: Vec<Uuid>,
    }

    /// Store these groups with their members, past every check.
    pub async fn insert_stored_groups(provider: &AmDbProvider, groups: Vec<StoredGroup>) {
        let now = OffsetDateTime::now_utc();
        let rows = groups.iter().map(|group| user_groups::ActiveModel {
            tenant_id: ActiveValue::Set(group.tenant_id),
            id: ActiveValue::Set(group.id),
            name: ActiveValue::Set(group.name.clone()),
            name_key: ActiveValue::Set(group.id.to_string()),
            state: ActiveValue::Set(group.state.as_smallint()),
            version: ActiveValue::Set(1),
            membership_revision: ActiveValue::Set(0),
            created_at: ActiveValue::Set(now),
            updated_at: ActiveValue::Set(now),
        });
        let links = groups.iter().flat_map(|group| {
            let members = group.members.iter();
            members.map(|user| user_group_memberships::ActiveModel {
                tenant_id: ActiveValue::Set(group.tenant_id),
                group_id: ActiveValue::Set(group.id),
                user_id: ActiveValue::Set(*user),
            })
        });
        let conn = provider.conn().expect("conn");
        let scope = AccessScope::allow_all();
        secure_insert_many::<user_groups::Entity>(rows.collect(), &scope, &conn)
            .await
            .expect("insert groups");
        secure_insert_many::<user_group_memberships::Entity>(links.collect(), &scope, &conn)
            .await
            .expect("insert memberships");
    }

    /// The users that are in any group of the tenant.
    pub async fn stored_members(provider: &AmDbProvider, tenant_id: Uuid) -> Vec<Uuid> {
        let conn = provider.conn().expect("conn");
        user_group_memberships::Entity::find()
            .secure()
            .scope_with(&AccessScope::for_tenant(tenant_id))
            .all(&conn)
            .await
            .expect("read memberships")
            .into_iter()
            .map(|link| link.user_id)
            .collect()
    }

    /// Store a removal of this moment past AM.
    pub async fn insert_removal(
        provider: &AmDbProvider,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
    ) {
        let removal = user_group_removals::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            group_id: ActiveValue::Set(group_id),
            user_id: ActiveValue::Set(user_id),
            revision: ActiveValue::Set(1),
            removed_at: ActiveValue::Set(OffsetDateTime::now_utc()),
        };
        let conn = provider.conn().expect("conn");
        secure_insert::<user_group_removals::Entity>(removal, &AccessScope::allow_all(), &conn)
            .await
            .expect("insert a removal");
    }

    /// The removals that are remembered in all tenants, by their numbers.
    pub async fn stored_removals(provider: &AmDbProvider) -> Vec<user_group_removals::Model> {
        let conn = provider.conn().expect("conn");
        let mut removals = user_group_removals::Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .all(&conn)
            .await
            .expect("read removals");
        removals.sort_unstable_by_key(|removal| removal.revision);
        removals
    }

    /// What a request without an `Idempotency-Key` records.
    #[must_use]
    pub fn unkeyed(tenant_id: Uuid) -> ChangeRecord {
        ChangeRecord {
            event_id: Uuid::new_v4(),
            requested_by: (&ctx_for(tenant_id)).into(),
            key: None,
        }
    }

    /// The result of a write that cannot be a repeated one.
    #[track_caller]
    pub fn fresh<T: std::fmt::Debug>(written: Written<T>) -> T {
        match written {
            Written::Fresh(value) => value,
            Written::Replayed(value) => panic!("unexpected replay: {value:?}"),
        }
    }

    /// The repository for tests about the groups themselves. No write has an
    /// `Idempotency-Key`.
    pub struct UnkeyedGroups(UserGroupRepoImpl);

    impl UnkeyedGroups {
        #[must_use]
        pub fn new(provider: &Arc<AmDbProvider>, outbox: &Arc<Outbox>) -> Self {
            Self(UserGroupRepoImpl::new(
                Arc::clone(provider),
                Arc::clone(outbox),
            ))
        }

        pub async fn create(
            &self,
            scope: &AccessScope,
            new: &NewUserGroup,
        ) -> Result<UserGroup, DomainError> {
            let record = unkeyed(new.tenant_id);
            self.0.create(scope, new, &record).await.map(fresh)
        }

        pub async fn update(
            &self,
            scope: &AccessScope,
            tenant_id: Uuid,
            group_id: Uuid,
            expected_version: i64,
            patch: &UserGroupPatch,
        ) -> Result<UserGroup, DomainError> {
            let record = unkeyed(tenant_id);
            self.0
                .update(scope, tenant_id, group_id, expected_version, patch, &record)
                .await
                .map(fresh)
        }

        pub async fn find(
            &self,
            scope: &AccessScope,
            tenant_id: Uuid,
            group_id: Uuid,
        ) -> Result<Option<UserGroupModel>, DomainError> {
            self.0.find(scope, tenant_id, group_id).await
        }

        /// The group as the store has it, in the form of the answers to a write.
        pub async fn stored(&self, tenant_id: Uuid, group_id: Uuid) -> UserGroup {
            let scope = AccessScope::for_tenant(tenant_id);
            let group = self.find(&scope, tenant_id, group_id).await.expect("find");
            group.expect("the group is stored").into()
        }

        pub async fn list(
            &self,
            scope: &AccessScope,
            tenant_id: Uuid,
            query: &ODataQuery,
        ) -> Result<Page<UserGroupModel>, DomainError> {
            self.0.list(scope, tenant_id, query).await
        }
    }

    /// The pipeline of production with a handler that hands the events to the
    /// test.
    pub struct EventCollector {
        pub pipeline: OutboxHandle,
        events: mpsc::UnboundedReceiver<AuditLine>,
    }

    struct Forward(mpsc::UnboundedSender<AuditLine>);

    #[async_trait]
    impl LeasedMessageHandler for Forward {
        async fn handle(&self, message: &OutboxMessage) -> MessageResult {
            let event = serde_json::from_slice(&message.payload).expect("an audit event");
            self.0.send(event).expect("the test listens");
            MessageResult::Ok
        }
    }

    impl EventCollector {
        pub async fn start(db: Db) -> Self {
            let (sender, events) = mpsc::unbounded_channel();
            let pipeline = Outbox::builder(db)
                .table_prefix(OUTBOX_TABLE_PREFIX)
                .expect("prefix")
                .processors(1)
                .queue(AUDIT_QUEUE, Partitions::of(AUDIT_PARTITIONS))
                .leased(Forward(sender))
                .start()
                .await
                .expect("start the outbox");
            Self { pipeline, events }
        }

        /// The next event. Without a wake it would come after a minute.
        pub async fn next(&mut self) -> AuditLine {
            tokio::time::timeout(Duration::from_secs(20), self.events.recv())
                .await
                .expect("an event in time")
                .expect("the pipeline runs")
        }
    }

    /// The events that the changes in `tenant_id` have committed, in order.
    ///
    /// It commits one more change as the end mark, because the absence of an
    /// event cannot be waited for.
    pub async fn committed_events(
        provider: &Arc<AmDbProvider>,
        outbox: &Arc<Outbox>,
        tenant_id: Uuid,
    ) -> Vec<AuditLine> {
        let mark = NewUserGroup {
            tenant_id,
            id: Uuid::new_v4(),
            name: group_name(&format!("end mark {}", Uuid::new_v4())),
        };
        let record = unkeyed(tenant_id);
        UserGroupRepoImpl::new(Arc::clone(provider), Arc::clone(outbox))
            .create(&AccessScope::for_tenant(tenant_id), &mark, &record)
            .await
            .expect("the end mark");

        let mut collector = EventCollector::start(provider.db()).await;
        let mut committed = Vec::new();
        loop {
            let event = collector.next().await;
            if event.group_id == Some(mark.id) {
                collector.pipeline.stop().await;
                return committed;
            }
            committed.push(event);
        }
    }
}

// ── HTTP request / response helpers ──────────────────────────────────

/// Build a JSON request with an attached [`SecurityContext`] extension.
/// `body` is optional — `None` produces an empty body and no
/// `Content-Type` header (matches RG harness behavior).
#[must_use]
pub fn json_request(
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
    ctx: SecurityContext,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);

    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }

    let body = match body {
        Some(json) => Body::from(serde_json::to_vec(&json).unwrap()),
        None => Body::empty(),
    };

    let mut req = builder.body(body).unwrap();
    req.extensions_mut().insert(ctx);
    req
}

/// Build a JSON request WITHOUT a [`SecurityContext`] extension. Used
/// by negative tests that probe what happens when the gateway-injected
/// `Extension<SecurityContext>` is missing.
#[must_use]
pub fn json_request_no_ctx(
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);

    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }

    let body = match body {
        Some(json) => Body::from(serde_json::to_vec(&json).unwrap()),
        None => Body::empty(),
    };

    builder.body(body).unwrap()
}

/// Read the response body as a JSON [`serde_json::Value`]. Returns
/// `serde_json::Value::Null` for empty / non-JSON bodies (per the RG
/// harness convention).
pub async fn response_body(resp: Response<Body>) -> serde_json::Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

/// Read the response status + parsed JSON body in one pass — the
/// standard tuple used by error-path assertions on the RFC 9457
/// `Problem` envelope.
pub async fn response_problem(resp: Response<Body>) -> (StatusCode, serde_json::Value) {
    let status = resp.status();
    let body = response_body(resp).await;
    (status, body)
}

// ── Seeding helpers used by the HTTP suite ───────────────────────────

/// Seed the platform root tenant with its closure self-row. The
/// resulting `root_id` is the tenant the test caller's
/// [`SecurityContext`] should scope to. The `tenant_type_uuid` is
/// stamped to [`harness_tenant_type_uuid`] so the user-ops surface
/// (which mandates a registry-resolvable tenant type) reaches its
/// happy path.
pub async fn seed_root(h: &Harness, root_id: Uuid) {
    insert_tenant_typed(&h.provider, root_id, None, "root", ACTIVE, false, 0)
        .await
        .expect("seed root tenant");
    insert_closure(&h.provider, root_id, root_id, 0, ACTIVE)
        .await
        .expect("seed root self-row");
}

/// Seed an active child tenant under `parent_id`. Inserts the child
/// row plus all closure rows along the ancestor chain — keeps the
/// test fixtures FK-clean even on the FK-enforcing Postgres backend.
/// Stamps [`harness_tenant_type_uuid`] on the row so user-ops
/// fixtures resolve cleanly.
pub async fn seed_active_child(
    h: &Harness,
    child_id: Uuid,
    parent_id: Uuid,
    name: &str,
    depth: i32,
) {
    insert_tenant_typed(
        &h.provider,
        child_id,
        Some(parent_id),
        name,
        ACTIVE,
        false,
        depth,
    )
    .await
    .expect("seed child tenant");
    insert_closure(&h.provider, child_id, child_id, 0, ACTIVE)
        .await
        .expect("seed child self-row");
    // Strict ancestor closure rows along the chain from `parent_id`
    // up to the root. `load_ancestor_chain_through_parent` would
    // discover them at runtime; here we only need `(parent_id,
    // child_id)` plus the root self-row already seeded.
    insert_closure(&h.provider, parent_id, child_id, 0, ACTIVE)
        .await
        .expect("seed (parent, child) closure row");
}

// =====================================================================
// END E2E HTTP harness
// =====================================================================

// =====================================================================
// Barrier topology shared by the carve-out and recursive-listing suites
// =====================================================================

/// `InTenantSubtree(root)` scope as the PDP emits it (barrier-respecting).
#[must_use]
pub fn respect_scope(root: Uuid) -> AccessScope {
    AccessScope::single(toolkit_security::ScopeConstraint::new(vec![
        toolkit_security::ScopeFilter::InTenantSubtree(
            toolkit_security::InTenantSubtreeScopeFilter::new(
                toolkit_security::pep_properties::RESOURCE_ID,
                root,
            ),
        ),
    ]))
}

/// Barrier-relaxed clone of [`respect_scope`] — what
/// `scope_util::relax_barriers` produces for the enumeration query, and
/// what a barrier-ignoring PDP scope looks like.
#[must_use]
pub fn relaxed_scope(root: Uuid) -> AccessScope {
    AccessScope::single(toolkit_security::ScopeConstraint::new(vec![
        toolkit_security::ScopeFilter::InTenantSubtree(
            toolkit_security::InTenantSubtreeScopeFilter::with_descendant_status(
                toolkit_security::pep_properties::RESOURCE_ID,
                root,
                false,
                Vec::new(),
            ),
        ),
    ]))
}

/// `$filter=contains(name,'<needle>')`.
#[must_use]
pub fn contains_name(needle: &str) -> toolkit_odata::ODataQuery {
    use toolkit_odata::ast::{Expr, Value};
    toolkit_odata::ODataQuery::default().with_filter(Expr::Function(
        "contains".to_owned(),
        vec![
            Expr::Identifier("name".to_owned()),
            Expr::Value(Value::String(needle.to_owned())),
        ],
    ))
}

/// Sort a set of ids so order-insensitive assertions compare equal.
#[must_use]
pub fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort();
    ids
}

/// Fixed ids for the barrier topology the recursive children listing is
/// pinned against (FEATURE `tenant-hierarchy-management`, section
/// "Recursive Visible-Set Resolution"; the expected visible sets are the
/// table at the top of `tests/list_descendants_integration.rs`):
///
/// ```text
/// root ─ x (managed, depth 1) ─ y (self-managed, depth 2) ─ yc (depth 3)
///      │                      └ xc (managed, depth 2)
///      └ s (self-managed, depth 1) ─ sc (managed, depth 2)
/// ```
pub struct BarrierTopology {
    pub root: Uuid,
    pub x: Uuid,
    pub xc: Uuid,
    pub s: Uuid,
    pub sc: Uuid,
    pub y: Uuid,
    pub yc: Uuid,
}

impl BarrierTopology {
    #[must_use]
    pub fn new() -> Self {
        Self {
            root: Uuid::from_u128(0x7000_0001),
            x: Uuid::from_u128(0x7000_0002),
            xc: Uuid::from_u128(0x7000_0003),
            s: Uuid::from_u128(0x7000_0004),
            sc: Uuid::from_u128(0x7000_0005),
            y: Uuid::from_u128(0x7000_0006),
            yc: Uuid::from_u128(0x7000_0007),
        }
    }
}

impl Default for BarrierTopology {
    fn default() -> Self {
        Self::new()
    }
}

/// Seed the topology with hand-pinned closure rows (`barrier = 1` iff a
/// self-managed tenant sits on the strict `(ancestor, descendant]`
/// path). Provider-based so the SQLite and Postgres harnesses share it.
/// Every tenant is `active`; `tenant_type_uuid` is nil.
#[allow(
    clippy::cognitive_complexity,
    reason = "linear, hand-wired seed of a small fixed topology; splitting it into per-subtree helpers would obscure the closure-row table the design spec pins"
)]
pub async fn seed_barrier_topology(
    provider: &Arc<AmDbProvider>,
    t: &BarrierTopology,
) -> Result<()> {
    // root
    insert_tenant(provider, t.root, None, "root", ACTIVE, false, 0).await?;
    insert_closure(provider, t.root, t.root, 0, ACTIVE).await?;
    // x — managed direct child of root
    insert_tenant(provider, t.x, Some(t.root), "x", ACTIVE, false, 1).await?;
    insert_closure(provider, t.x, t.x, 0, ACTIVE).await?;
    insert_closure(provider, t.root, t.x, 0, ACTIVE).await?;
    // s — self-managed direct child of root (barrier from root)
    insert_tenant(provider, t.s, Some(t.root), "s", ACTIVE, true, 1).await?;
    insert_closure(provider, t.s, t.s, 0, ACTIVE).await?;
    insert_closure(provider, t.root, t.s, 1, ACTIVE).await?;
    // xc — managed grandchild via x
    insert_tenant(provider, t.xc, Some(t.x), "xc", ACTIVE, false, 2).await?;
    insert_closure(provider, t.xc, t.xc, 0, ACTIVE).await?;
    insert_closure(provider, t.x, t.xc, 0, ACTIVE).await?;
    insert_closure(provider, t.root, t.xc, 0, ACTIVE).await?;
    // sc — managed child under self-managed s (barrier from root)
    insert_tenant(provider, t.sc, Some(t.s), "sc", ACTIVE, false, 2).await?;
    insert_closure(provider, t.sc, t.sc, 0, ACTIVE).await?;
    insert_closure(provider, t.s, t.sc, 0, ACTIVE).await?;
    insert_closure(provider, t.root, t.sc, 1, ACTIVE).await?;
    // y — self-managed direct child of x (barrier from root and x)
    insert_tenant(provider, t.y, Some(t.x), "y", ACTIVE, true, 2).await?;
    insert_closure(provider, t.y, t.y, 0, ACTIVE).await?;
    insert_closure(provider, t.x, t.y, 1, ACTIVE).await?;
    insert_closure(provider, t.root, t.y, 1, ACTIVE).await?;
    // yc — managed child under y (barrier from root and x, not from y)
    insert_tenant(provider, t.yc, Some(t.y), "yc", ACTIVE, false, 3).await?;
    insert_closure(provider, t.yc, t.yc, 0, ACTIVE).await?;
    insert_closure(provider, t.y, t.yc, 0, ACTIVE).await?;
    insert_closure(provider, t.x, t.yc, 1, ACTIVE).await?;
    insert_closure(provider, t.root, t.yc, 1, ACTIVE).await?;
    Ok(())
}

// ---------------------------------------------------------------------
// Postgres bring-up (testcontainers).
// ---------------------------------------------------------------------
//
// Gated behind `#[cfg(feature = "integration")]` because pulling up a
// container per test requires Docker on the host and is therefore not
// part of the default test run. Enable explicitly with
// `cargo test -p cf-gears-account-management --features integration ...`.

#[cfg(feature = "integration")]
pub mod pg {
    //! Postgres `testcontainers` harness. Mirrors the in-memory
    //! `SQLite` shape (`provider`, `repo`) and adds an auxiliary
    //! `sea_orm::DatabaseConnection` (`ddl_conn`) for one-time DDL
    //! bypass. The container handle is held via `_container` so the
    //! Postgres instance lives until `PgHarness` is dropped.

    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Result;
    use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};
    use testcontainers::{ContainerRequest, ImageExt, runners::AsyncRunner};
    use testcontainers_modules::postgres::Postgres;
    use toolkit_db::migration_runner::run_migrations_for_testing;
    use toolkit_db::{ConnectOpts, connect_db};

    use account_management::Migrator;
    use account_management::infra::storage::repo_impl::{AmDbProvider, TenantRepoImpl};
    use sea_orm_migration::MigratorTrait;

    /// Bring-up output for the Postgres path. `ddl_conn` is the only
    /// place `execute_unprepared` runs (DROP CONSTRAINT / DROP INDEX
    /// for anomaly seeding); every data write goes through `provider`
    /// via `SecureORM`. `_container` keeps the testcontainers handle
    /// alive — dropping the harness tears the container down.
    pub struct PgHarness {
        pub repo: Arc<TenantRepoImpl>,
        pub provider: Arc<AmDbProvider>,
        /// See [`super::groups::idle_outbox`].
        pub outbox: Arc<toolkit_db::outbox::Outbox>,
        pub ddl_conn: sea_orm::DatabaseConnection,
        /// The port of the server on this machine.
        pub port: u16,
        /// Of the server, without the name of a database.
        server: String,
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    impl PgHarness {
        /// The same handles in the type that both databases share.
        #[must_use]
        pub fn harness(&self) -> super::Harness {
            super::Harness {
                repo: Arc::clone(&self.repo),
                provider: Arc::clone(&self.provider),
                outbox: Arc::clone(&self.outbox),
            }
        }

        /// Another pool to the same database, as another replica has it.
        ///
        /// # Panics
        ///
        /// If the server refuses the connection.
        pub async fn another_pool(&self, connections: u32) -> Arc<AmDbProvider> {
            super::pool(&format!("{}/app", self.server), connections).await
        }

        /// The port of the server on this machine.
        #[must_use]
        pub fn port(&self) -> u16 {
            let (_, port) = self.server.rsplit_once(':').expect("a port");
            port.parse().expect("a number")
        }

        /// As [`Self::another_pool`], through whatever listens on this port and
        /// passes the bytes on.
        ///
        /// # Panics
        ///
        /// If the server refuses the connection.
        pub async fn pool_through(&self, port: u16, connections: u32) -> Arc<AmDbProvider> {
            let (server, _) = self.server.rsplit_once(':').expect("a port");
            super::pool(&format!("{server}:{port}/app"), connections).await
        }

        /// Another database on the same server, with the tables of AM.
        ///
        /// # Panics
        ///
        /// If the server refuses it or a migration fails.
        pub async fn another_harness(&self, name: &str) -> super::Harness {
            let dsn = self.database(name).await;
            let opts = ConnectOpts {
                max_conns: Some(2),
                ..ConnectOpts::default()
            };
            let db = connect_db(&dsn, opts).await.expect("connect");
            super::migrated(db).await.expect("migrations")
        }

        /// Wait until this many sessions wait for a lock.
        ///
        /// # Panics
        ///
        /// If they do not within 20 seconds.
        pub async fn until_waiting(&self, sessions: i64) {
            let waiting =
                "SELECT count(*) AS n FROM pg_stat_activity WHERE wait_event_type = 'Lock'";
            let seen = tokio::time::timeout(Duration::from_secs(20), async {
                while self.count(waiting).await != sessions {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            seen.await.expect("the sessions wait in time");
        }

        /// The number that this query gives as `n`.
        ///
        /// # Panics
        ///
        /// If the query fails.
        pub async fn count(&self, sql: &str) -> i64 {
            let statement = Statement::from_string(DbBackend::Postgres, sql);
            let row = self.ddl_conn.query_one_raw(statement).await;
            let row = row.expect("query").expect("one row");
            row.try_get("", "n").expect("a number")
        }

        /// The plan that Postgres makes for a statement with these values.
        /// Nothing in the settings forbids another one.
        ///
        /// # Panics
        ///
        /// If the statement is wrong or there are too few values.
        pub async fn plan(&self, sql: &str, values: &str) -> String {
            self.explain("auto", sql, values).await
        }

        /// The plan for any values, which Postgres makes for a statement that it
        /// runs often. It cannot use what it knows about the values.
        ///
        /// # Panics
        ///
        /// As [`Self::plan`].
        pub async fn generic_plan(&self, sql: &str, values: &str) -> String {
            self.explain("force_generic_plan", sql, values).await
        }

        async fn explain(&self, mode: &str, sql: &str, values: &str) -> String {
            let tx = self.ddl_conn.begin().await.expect("begin");
            let arguments = if values.is_empty() {
                String::new()
            } else {
                format!("({values})")
            };
            for sql in [
                format!("SET LOCAL plan_cache_mode = {mode}"),
                format!("PREPARE statement AS {sql}"),
            ] {
                tx.execute_unprepared(&sql).await.expect("prepare");
            }
            let explain = format!("EXPLAIN EXECUTE statement{arguments}");
            let explain = Statement::from_string(DbBackend::Postgres, explain);
            let rows = tx.query_all_raw(explain).await.expect("explain");
            let lines = rows.iter().map(|row| row.try_get_by_index::<String>(0));
            let lines: Result<Vec<_>, _> = lines.collect();
            tx.execute_unprepared("DEALLOCATE statement")
                .await
                .expect("deallocate");
            lines.expect("text").join("\n")
        }

        /// The DSN of an empty database on the same server.
        ///
        /// # Panics
        ///
        /// If the server refuses to create it.
        pub async fn empty_database(&self) -> String {
            self.database("empty").await
        }

        /// As [`Self::empty_database`], with this name.
        ///
        /// # Panics
        ///
        /// If the server refuses to create it.
        pub async fn database(&self, name: &str) -> String {
            let create = format!("CREATE DATABASE {name}");
            let created = self.ddl_conn.execute_unprepared(&create).await;
            created.expect("create a database");
            format!("{}/{name}", self.server)
        }
    }

    /// Spin up a fresh Postgres container, run the AM migrations
    /// against it, and return the production-shaped
    /// `(provider, repo)` pair plus the auxiliary DDL connection.
    ///
    /// # Errors
    ///
    /// Returns an error if the Docker daemon is unreachable, the
    /// container fails to become ready inside the wait window, or
    /// migrations fail. Tests that call this helper `expect(...)` it
    /// — a missing Docker daemon shows up as a clear container-start
    /// failure rather than a silent skip.
    pub async fn bring_up_postgres() -> Result<PgHarness> {
        bring_up(test_containers::postgres()).await
    }

    /// As [`bring_up_postgres`], for a container with settings of its own.
    ///
    /// # Errors
    ///
    /// The errors of [`bring_up_postgres`].
    pub async fn bring_up(request: ContainerRequest<Postgres>) -> Result<PgHarness> {
        let request = request
            .with_env_var("POSTGRES_PASSWORD", "pass")
            .with_env_var("POSTGRES_USER", "user")
            .with_env_var("POSTGRES_DB", "app");
        let container = request.start().await?;
        let port = container.get_host_port_ipv4(5432).await?;
        wait_for_tcp("127.0.0.1", port, Duration::from_secs(30)).await?;

        let server = format!("postgres://user:pass@127.0.0.1:{port}");
        let dsn = format!("{server}/app");
        let db = connect_db(&dsn, ConnectOpts::default()).await?;
        let provider: Arc<AmDbProvider> = Arc::new(AmDbProvider::new(db.clone()));

        // Migrations through the toolkit-db migration runner so the
        // `_test`-prefixed schema_migrations table matches the
        // SQLite path's bookkeeping byte-for-byte.
        run_migrations_for_testing(&db, Migrator::migrations())
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;

        let outbox = super::groups::idle_outbox(db.clone()).await?;

        // Auxiliary raw `sea_orm::DatabaseConnection` solely for DDL
        // bypass (DROP CONSTRAINT / DROP INDEX). Every data-side
        // write still goes through `provider` / `SecureORM`.
        let ddl_conn = sea_orm::Database::connect(&dsn).await?;

        Ok(PgHarness {
            repo: Arc::new(TenantRepoImpl::new(Arc::clone(&provider))),
            provider,
            outbox,
            ddl_conn,
            port,
            server,
            _container: container,
        })
    }

    impl PgHarness {
        /// The same database, reached through `port` of this machine: something
        /// there passes the bytes on to the server.
        ///
        /// # Errors
        ///
        /// Returns an error if the connection fails.
        pub async fn harness_through(&self, port: u16) -> Result<super::Harness> {
            let dsn = format!("postgres://user:pass@127.0.0.1:{port}/app");
            let db = connect_db(&dsn, ConnectOpts::default()).await?;
            let provider = Arc::new(AmDbProvider::new(db));
            Ok(super::Harness {
                repo: Arc::new(TenantRepoImpl::new(Arc::clone(&provider))),
                provider,
                outbox: Arc::clone(&self.outbox),
            })
        }
    }

    /// Drop a named constraint via the auxiliary DDL connection.
    /// Call sites are bounded to "make it possible to seed an
    /// anomalous shape that the FKs would otherwise reject"; never
    /// used to alter behaviour the integrity check then observes.
    ///
    /// # Errors
    ///
    /// Returns an error if the DDL statement fails (constraint name
    /// typo, connection lost).
    pub async fn drop_constraint(
        ddl_conn: &sea_orm::DatabaseConnection,
        table: &str,
        constraint: &str,
    ) -> Result<()> {
        let sql = format!("ALTER TABLE {table} DROP CONSTRAINT {constraint};");
        ddl_conn.execute_unprepared(&sql).await?;
        Ok(())
    }

    /// Drop the `ux_tenants_single_root` partial unique index so a
    /// test can seed two roots and exercise the
    /// `RootCountAnomaly` classifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the DDL statement fails.
    pub async fn drop_unique_root_index(ddl_conn: &sea_orm::DatabaseConnection) -> Result<()> {
        ddl_conn
            .execute_unprepared("DROP INDEX IF EXISTS ux_tenants_single_root;")
            .await?;
        Ok(())
    }

    async fn wait_for_tcp(host: &str, port: u16, timeout: Duration) -> Result<()> {
        use tokio::{
            net::TcpStream,
            time::{Instant, sleep},
        };
        let deadline = Instant::now() + timeout;
        loop {
            if TcpStream::connect((host, port)).await.is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                anyhow::bail!("timeout waiting for {host}:{port}");
            }
            sleep(Duration::from_millis(200)).await;
        }
    }
}

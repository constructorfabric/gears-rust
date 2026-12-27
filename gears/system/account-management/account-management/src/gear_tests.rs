//! Gear-level lifecycle tests. These are deliberately narrow —
//! the full DB wiring is exercised via integration tests; here we
//! verify the cooperative cancellation contract.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    reason = "test helpers"
)]

use std::sync::Arc;
use toolkit_gts::gts_id;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use account_management_sdk::IdpPluginClient;

use crate::config::{AccountManagementConfig, ReaperConfig, RetentionConfig};
use crate::domain::bootstrap::BootstrapConfig;
use crate::domain::root_type::RootTypeConfig;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::resource_checker::InertResourceOwnershipChecker;
use crate::domain::tenant::service::TenantService;
use crate::domain::tenant::test_support::{
    FakeIdpProvisioner, FakeOutcome, FakeTenantRepo, mock_enforcer,
};

use crate::domain::bootstrap::BootstrapService;
use crate::domain::tenant::TenantRepo;
use crate::gear::{
    handle_bootstrap_failure, join_background_tasks, report_identity_plugin_off, run_and_see_stop,
    run_until_stop,
};
use crate::test_support::event_lines::contains_all;

/// Test-only helper that combines bootstrap config validation + saga
/// execution in one call, mirroring the split init/serve production
/// flow. Generic over `R: TenantRepo` so tests can pass
/// `Arc<FakeTenantRepo>` directly.
#[allow(
    clippy::cognitive_complexity,
    reason = "flat dispatch over the FEATURE-pinned strict/non-strict matrix"
)]
async fn run_bootstrap_phase<R: TenantRepo + 'static>(
    bootstrap: Option<BootstrapConfig>,
    idp_required: bool,
    repo: Arc<R>,
    idp: Arc<dyn IdpPluginClient>,
    types_registry: Arc<dyn types_registry_sdk::PlatformTypesRegistryApi>,
) -> anyhow::Result<()> {
    let Some(boot_cfg) = bootstrap else {
        return Ok(());
    };
    if let Err(err) = boot_cfg.validate() {
        if boot_cfg.strict {
            return Err(anyhow::anyhow!(
                "bootstrap configuration invalid (strict mode): {err}"
            ));
        }
        tracing::warn!(
            error = %err,
            "bootstrap configuration invalid (non-strict); skipping bootstrap"
        );
        return Ok(());
    }
    let strict = boot_cfg.strict;
    let mut bootstrap_svc = BootstrapService::new(
        repo,
        idp,
        boot_cfg,
        root_type_cfg(),
        std::time::Duration::ZERO,
    );
    bootstrap_svc = bootstrap_svc
        .with_types_registry(types_registry)
        .with_idp_required(idp_required);
    match bootstrap_svc.run().await {
        Ok(root) => {
            tracing::info!(root_id = %root.id, "platform bootstrap saga completed");
            Ok(())
        }
        Err(err) => handle_bootstrap_failure(err, strict),
    }
}

#[tokio::test(start_paused = true)]
async fn stateful_task_shuts_down_on_cancel() {
    // Run the equivalent of `serve` (retention + reaper as two
    // independent `tokio::spawn` tasks under child tokens) and
    // prove that cancelling the root token shuts down both
    // children promptly.
    //
    // `start_paused = true` switches `tokio::time` to a virtual
    // clock: `interval.tick()`, `sleep(...)`, and `timeout(...)`
    // below all advance against virtual time. The runtime
    // auto-advances when no task is runnable, so the "wait a
    // couple of ticks" step is deterministic and does not consume
    // real wall-clock time. Without the pause, the previous shape
    // burned ~80ms of real time per test run and made the test
    // sensitive to a slow CI runner under load.
    let root = uuid::Uuid::from_u128(0x100);
    let repo = Arc::new(FakeTenantRepo::with_root(root));
    let svc = Arc::new(TenantService::new(
        repo,
        Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok)),
        Arc::new(InertResourceOwnershipChecker),
        crate::domain::tenant_type::inert_tenant_type_checker(),
        mock_enforcer(),
        AccountManagementConfig {
            retention: RetentionConfig {
                tick_secs: 1,
                ..RetentionConfig::default()
            },
            reaper: ReaperConfig {
                tick_secs: 1,
                ..ReaperConfig::default()
            },
            ..AccountManagementConfig::default()
        },
    ));

    let cancel = CancellationToken::new();
    let retention_cancel = cancel.child_token();
    let reaper_cancel = cancel.child_token();
    let retention_svc = svc.clone();
    let reaper_svc = svc;

    let retention_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(20));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // `biased;` ensures cancellation is checked before
            // `interval.tick()` when both are ready. Without it,
            // tokio's random branch selection can let the tick win
            // after a cancel signal is already pending, firing one
            // extra `hard_delete_batch` after shutdown.
            tokio::select! {
                biased;
                () = retention_cancel.cancelled() => break,
                _tick = interval.tick() => {
                    let _ = retention_svc.hard_delete_batch(8).await;
                }
            }
        }
    });
    let reaper_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(20));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = reaper_cancel.cancelled() => break,
                _tick = interval.tick() => {
                    let _ = reaper_svc
                        .reap_stuck_provisioning(std::time::Duration::from_secs(1))
                        .await;
                }
            }
        }
    });

    // Let the children run a couple of ticks.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    cancel.cancel();
    // Both child tasks must exit within the timeout window AND
    // return `Ok(())` from their `JoinHandle`. A `tokio::time::timeout`
    // alone only proves they finished; if either task had panicked,
    // the join would still resolve (with `Err(JoinError)`), and an
    // `is_ok()` check on the outer timeout result would silently
    // pass over the panic.
    let join = tokio::time::timeout(std::time::Duration::from_millis(200), async move {
        tokio::join!(retention_handle, reaper_handle)
    })
    .await
    .expect("retention + reaper tasks must both exit within 200ms of cancel");
    let (retention_res, reaper_res) = join;
    retention_res.expect("retention task must exit without panic on cooperative cancel");
    reaper_res.expect("reaper task must exit without panic on cooperative cancel");
}

/// One tick panics. The log names it and what else stops, the others are
/// cancelled, and `serve` gets the error that ends the gear.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_tick_that_panics_ends_the_others_and_the_log_says_what_stops() {
    let cancel = CancellationToken::new();
    let survivor = tokio::spawn({
        let cancel = cancel.clone();
        async move { cancel.cancelled().await }
    });
    let broken = tokio::spawn(async { panic!("no such row") });

    let ended = join_background_tasks([("reaper", survivor), ("retention", broken)], &cancel);
    let ended = tokio::time::timeout(std::time::Duration::from_secs(10), ended).await;

    let err = ended.expect("nobody goes on").expect_err("the panic");
    assert!(err.to_string().contains("retention"), "{err}");
    assert!(!logs_contain("delivers no audit events"), "it still does");
    logs_assert(|lines| {
        let mut errors = lines.iter().filter(|line| line.contains("ERROR"));
        let (Some(line), None) = (errors.next(), errors.next()) else {
            return Err(format!("expected one error, got {lines:?}"));
        };
        contains_all(
            line,
            [
                "task=\"retention\"",
                "no such row",
                "sweeps no unfinished deletions of users and user groups",
                "audit events of user groups are still delivered",
            ],
        )
    });
}

/// The process goes on with its requests, and every change of a group has an audit
/// event. `serve` stops their delivery when this ends.
#[tokio::test(start_paused = true)]
async fn after_a_tick_that_panics_the_audit_events_go_on_until_the_stop() {
    let stop = CancellationToken::new();
    let tasks = |end: fn()| {
        let task = tokio::spawn(async move { end() });
        [("retention", task)]
    };
    let cancel = stop.child_token();
    let broken = run_until_stop(tasks(|| panic!("no such row")), &cancel, &stop);
    let mut broken = std::pin::pin!(broken);

    let early = tokio::time::timeout(std::time::Duration::from_hours(1), &mut broken).await;
    assert!(early.is_err(), "the outbox would stop now");

    stop.cancel();
    broken.await.expect_err("the panic");
    let clean = run_until_stop(tasks(|| {}), &cancel, &stop).await;
    clean.expect("a clean stop");
}

/// The background tasks can need most of the time that the runtime gives to a
/// stop. The writes must not add their own time to it: the outbox comes after them.
#[tokio::test(start_paused = true)]
async fn the_time_of_a_stop_counts_from_its_beginning() {
    const SECOND: std::time::Duration = std::time::Duration::from_secs(1);
    let stop = CancellationToken::new();
    let begin = tokio::time::Instant::now();
    let tasks = async {
        stop.cancelled().await;
        tokio::time::sleep(SECOND * 9).await;
        "stopped"
    };

    let ((ended, stopped), ()) = tokio::join!(run_and_see_stop(tasks, &stop), async {
        tokio::time::sleep(SECOND).await;
        stop.cancel();
    });

    assert_eq!(begin.elapsed(), SECOND * 10);
    assert_eq!((ended, stopped - begin), ("stopped", SECOND));

    // They end without a stop when the bootstrap fails.
    let failed = tokio::time::sleep(SECOND);
    let ((), stopped) = run_and_see_stop(failed, &CancellationToken::new()).await;
    assert_eq!(stopped - begin, SECOND * 11);
}

/// Without the plugins authorization learns nothing about the groups of AM. That is
/// worth a warning only where somebody uses these groups.
#[tracing_test::traced_test]
#[test]
fn a_provider_that_is_switched_off_is_a_warning_only_where_groups_are_used() {
    use crate::config::{GrantsConfig, UserGroupsConfig};
    use crate::domain::user_group::grants::GrantMode;
    let config = |enabled: bool, mode: GrantMode| UserGroupsConfig {
        enabled,
        grants: GrantsConfig {
            mode,
            ..GrantsConfig::default()
        },
        ..UserGroupsConfig::default()
    };

    for (enabled, mode) in [
        (false, GrantMode::Disabled),
        (true, GrantMode::Disabled),
        (false, GrantMode::Required),
    ] {
        report_identity_plugin_off(&config(enabled, mode));
    }

    logs_assert(|lines| {
        let levels = lines.iter().map(|line| line.contains(" WARN "));
        let levels: Vec<_> = levels.collect();
        // One line that the plugins are off each time, and the warning after it.
        if levels != [false, false, true, false, true] {
            return Err(format!("other lines: {lines:?}"));
        }
        for (line, used) in [
            (lines[2], "user_groups_enabled=true grant_mode=disabled"),
            (lines[4], "user_groups_enabled=false grant_mode=required"),
        ] {
            contains_all(
                line,
                [
                    used,
                    "gets no groups from account management",
                    "another provider",
                ],
            )?;
        }
        Ok(())
    });
}

#[tokio::test]
async fn ticks_that_end_after_the_stop_are_no_error() {
    let cancel = CancellationToken::new();
    let tasks = ["reaper", "retention"].map(|name| {
        let cancel = cancel.clone();
        (name, tokio::spawn(async move { cancel.cancelled().await }))
    });
    cancel.cancel();

    let ended = join_background_tasks(tasks, &cancel).await;

    ended.expect("a clean stop");
}

// ---------------------------------------------------------------------
// run_bootstrap_phase strict-mode matrix
//
// Pins the four lifecycle outcomes documented on `run_bootstrap_phase`:
//
//   bootstrap = None                                  → Ok (skip)
//   bootstrap = Some(invalid, strict=true)            → Err (init-fatal)
//   bootstrap = Some(invalid, strict=false)           → Ok (logged)
//   bootstrap = Some(valid)  + run() Err + strict=true  → Err (init-fatal)
//   bootstrap = Some(valid)  + run() Err + strict=false → Ok (logged)
//   bootstrap = Some(valid)  + run() Ok                 → Ok (success)
//
// Saga `run()` Ok / Err are driven through the existing `FakeOutcome`
// + `FakeTenantRepo` infra; no `BootstrapService` mocking required.
// ---------------------------------------------------------------------

const ROOT_TENANT_TYPE: &str = gts_id!("cf.core.am.tenant_type.v1~cf.core.am.platform.v1~");

fn root_type_cfg() -> RootTypeConfig {
    RootTypeConfig {
        gts_id: gts::GtsTypeId::new(ROOT_TENANT_TYPE),
        idp_provisioning: false,
    }
}

fn root_id() -> Uuid {
    Uuid::from_u128(0x100)
}

fn valid_bootstrap_cfg(strict: bool) -> BootstrapConfig {
    BootstrapConfig {
        root_id: root_id(),
        root_name: "platform-root".into(),
        root_tenant_type: Some(gts::GtsTypeId::new(ROOT_TENANT_TYPE)),
        root_tenant_type_idp_provisioning: Some(false),
        root_tenant_metadata: None,
        idp_wait_timeout: std::time::Duration::from_secs(1),
        idp_retry_backoff_initial: std::time::Duration::from_secs(1),
        idp_retry_backoff_max: std::time::Duration::from_secs(1),
        strict,
    }
}

fn invalid_bootstrap_cfg(strict: bool) -> BootstrapConfig {
    // Default carries `Uuid::nil()` which fails `validate()`. We then
    // flip `strict` to drive the validate-failure branch.
    BootstrapConfig {
        strict,
        ..BootstrapConfig::default()
    }
}

#[tokio::test]
async fn run_bootstrap_phase_none_skips_saga() {
    // The `None` slot is the "deployment bootstraps out of band"
    // contract (multi-region splits, CI smoke tests, unit-test
    // harnesses). The phase MUST NOT touch the IdP.
    let repo = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::CleanFailure));
    let registry = stub_types_registry();
    run_bootstrap_phase(
        None,
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        registry,
    )
    .await
    .expect("bootstrap=None must succeed silently");
    assert_eq!(
        idp.provision_call_count(),
        0,
        "bootstrap=None must not invoke the IdP plugin"
    );
}

#[tokio::test]
async fn run_bootstrap_phase_strict_invalid_config_returns_error() {
    let repo = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let registry = stub_types_registry();
    let err = run_bootstrap_phase(
        Some(invalid_bootstrap_cfg(true)),
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        registry,
    )
    .await
    .expect_err("strict + invalid config must surface as init-fatal");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("invalid (strict mode)"),
        "expected 'invalid (strict mode)' in error message, got: {msg}"
    );
    assert_eq!(
        idp.provision_call_count(),
        0,
        "strict-invalid path must not reach the IdP plugin"
    );
}

#[tokio::test]
async fn run_bootstrap_phase_nonstrict_invalid_config_proceeds() {
    let repo = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let registry = stub_types_registry();
    run_bootstrap_phase(
        Some(invalid_bootstrap_cfg(false)),
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        registry,
    )
    .await
    .expect("non-strict + invalid config must proceed (logged + skipped)");
    assert_eq!(
        idp.provision_call_count(),
        0,
        "non-strict-invalid path must not reach the IdP plugin"
    );
}

#[tokio::test]
async fn run_bootstrap_phase_valid_with_active_root_succeeds() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_at_status(&repo, TenantStatus::Active);
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let registry = stub_types_registry();
    run_bootstrap_phase(
        Some(valid_bootstrap_cfg(true)),
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        registry,
    )
    .await
    .expect("active root + valid cfg must skip idempotently");
    assert_eq!(
        idp.provision_call_count(),
        0,
        "idempotent skip must not call provision_tenant"
    );
}

#[tokio::test(start_paused = true)]
async fn run_bootstrap_phase_strict_run_failure_returns_error() {
    // saga `run()` returns Err → strict=true → init-fatal.
    // CleanFailure perpetually + 1s deadline = IdpUnavailable surfaces
    // after the first retry sleep advances virtual time past deadline.
    let repo = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::CleanFailure));
    let registry = stub_types_registry();
    let err = run_bootstrap_phase(
        Some(valid_bootstrap_cfg(true)),
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        registry,
    )
    .await
    .expect_err("strict + saga failure must propagate as init-fatal");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("failed (strict mode)"),
        "expected 'failed (strict mode)' in error message, got: {msg}"
    );
}

#[tokio::test(start_paused = true)]
async fn run_bootstrap_phase_nonstrict_run_failure_proceeds() {
    // saga `run()` returns Err → strict=false → logged + Ok.
    let repo = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::CleanFailure));
    let registry = stub_types_registry();
    run_bootstrap_phase(
        Some(valid_bootstrap_cfg(false)),
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        registry,
    )
    .await
    .expect("non-strict + ordinary saga failure must proceed (logged)");
}

#[tokio::test]
async fn run_bootstrap_phase_nonstrict_root_id_drift_is_fatal() {
    let repo = Arc::new(FakeTenantRepo::new());
    let expected_type = gts::GtsId::try_new(ROOT_TENANT_TYPE)
        .expect("valid root type")
        .to_uuid();
    seed_root_with_binding(
        &repo,
        Uuid::from_u128(0xDEAD),
        expected_type,
        TenantStatus::Active,
    );
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));

    let error = run_bootstrap_phase(
        Some(valid_bootstrap_cfg(false)),
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        stub_types_registry(),
    )
    .await
    .expect_err("root id drift must bypass bootstrap.strict=false");

    assert!(error.to_string().contains("root binding mismatch"));
    assert_eq!(idp.provision_call_count(), 0);
}

#[tokio::test]
async fn run_bootstrap_phase_nonstrict_root_type_drift_is_fatal() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_binding(&repo, root_id(), Uuid::nil(), TenantStatus::Active);
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));

    let error = run_bootstrap_phase(
        Some(valid_bootstrap_cfg(false)),
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        stub_types_registry(),
    )
    .await
    .expect_err("root type drift must bypass bootstrap.strict=false");

    assert!(error.to_string().contains("root binding mismatch"));
    assert_eq!(idp.provision_call_count(), 0);
}

#[tokio::test]
async fn run_bootstrap_phase_nonstrict_suspended_root_is_fatal() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_at_status(&repo, TenantStatus::Suspended);
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));

    let error = run_bootstrap_phase(
        Some(valid_bootstrap_cfg(false)),
        false,
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        stub_types_registry(),
    )
    .await
    .expect_err("invalid root lifecycle must bypass bootstrap.strict=false");

    assert!(error.to_string().contains("root binding mismatch"));
    assert_eq!(idp.provision_call_count(), 0);
}

fn seed_root_at_status(repo: &FakeTenantRepo, status: TenantStatus) {
    let tenant_type_uuid = gts::GtsId::try_new(ROOT_TENANT_TYPE)
        .expect("valid root type")
        .to_uuid();
    seed_root_with_binding(repo, root_id(), tenant_type_uuid, status);
}

fn seed_root_with_binding(
    repo: &FakeTenantRepo,
    id: Uuid,
    tenant_type_uuid: Uuid,
    status: TenantStatus,
) {
    use crate::domain::tenant::model::TenantModel;
    use time::OffsetDateTime;
    let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("epoch");
    repo.insert_tenant_raw(TenantModel {
        id,
        parent_id: None,
        name: "platform-root".into(),
        status,
        self_managed: false,
        tenant_type_uuid,
        depth: 0,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    });
}

/// The registry bootstrap preflight reads; see
/// [`bootstrap_registry`](crate::infra::types_registry::test_helpers::bootstrap_registry).
fn stub_types_registry() -> Arc<dyn types_registry_sdk::PlatformTypesRegistryApi> {
    crate::infra::types_registry::test_helpers::bootstrap_registry()
}

mod no_seed_startup_tests {
    use std::sync::Arc;

    use account_management_sdk::gts::{USER_GROUP_RG_TYPE_CODE, USER_RESOURCE_TYPE};
    use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};

    use async_trait::async_trait;
    use authz_resolver_sdk::{
        AuthZResolverApi,
        models::{EvaluationRequest, EvaluationResponse, EvaluationResponseContext},
    };
    use sea_orm_migration::{MigrationTrait, MigratorTrait};
    use serde_json::{Value, json};
    use toolkit::gts_publication::GtsPublicationCapability as _;
    use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};
    use toolkit_canonical_errors::CanonicalError;
    use toolkit_db::migration_runner::run_migrations_for_testing;
    use toolkit_db::{ConnectOpts, DBProvider, Db, connect_db};
    use toolkit_security::PlatformSecurityContext;
    use types_registry_sdk::testing_platform::MockTypesRegistry;
    use types_registry_sdk::{
        EntityField, FieldSelection, GtsTypeId, PlatformTypesRegistryApi,
        PlatformTypesRegistryApiExt, Projection, ReadOptions,
    };

    use crate::gear::AccountManagementGear;

    use super::ROOT_TENANT_TYPE;

    struct StartupConfig {
        account_management: Value,
    }

    impl ConfigProvider for StartupConfig {
        fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
            (gear_name == "account-management").then_some(&self.account_management)
        }
    }

    struct PermitAllAuthz;

    /// Permits every request within the caller's own tenant, as Resource
    /// Group's tenant-scoped writes require.
    struct PermitOwnTenantAuthz;

    #[async_trait]
    impl AuthZResolverApi for PermitOwnTenantAuthz {
        async fn evaluate(
            &self,
            _ctx: PlatformSecurityContext,
            request: EvaluationRequest,
        ) -> Result<EvaluationResponse, CanonicalError> {
            let tenant_id = request
                .subject
                .properties
                .get("tenant_id")
                .and_then(|v| v.as_str())
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .unwrap_or(uuid::Uuid::nil());
            Ok(EvaluationResponse {
                decision: true,
                context: EvaluationResponseContext {
                    constraints: vec![Constraint {
                        predicates: vec![Predicate::In(InPredicate::new(
                            toolkit_security::pep_properties::OWNER_TENANT_ID,
                            [tenant_id],
                        ))],
                    }],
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

    #[async_trait]
    impl AuthZResolverApi for PermitAllAuthz {
        async fn evaluate(
            &self,
            _ctx: PlatformSecurityContext,
            _request: EvaluationRequest,
        ) -> Result<EvaluationResponse, CanonicalError> {
            Ok(EvaluationResponse {
                decision: true,
                context: EvaluationResponseContext::default(),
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

    async fn migrated_sqlite(migrations: Vec<Box<dyn MigrationTrait>>) -> Db {
        let db = connect_db(
            "sqlite::memory:",
            ConnectOpts {
                max_conns: Some(1),
                min_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("connect in-memory SQLite");
        run_migrations_for_testing(&db, migrations)
            .await
            .expect("apply gear migrations");
        db
    }

    fn context(
        gear_name: &'static str,
        config: Arc<dyn ConfigProvider>,
        hub: Arc<ClientHub>,
        db: Db,
    ) -> GearCtx {
        GearCtx::new(
            gear_name,
            uuid::Uuid::new_v4(),
            config,
            hub,
            tokio_util::sync::CancellationToken::new(),
        )
        .with_db(DBProvider::new(db))
    }

    /// With only the request API in the hub, AM's publication cannot bind its
    /// backend — the tenant API does not stand in for the platform API — and AM's
    /// `init` refuses to build services without it. (Request paths read only
    /// through the tenant API (types-registry SPEC §8.4); both are wired before the application group.)
    #[tokio::test]
    async fn without_the_platform_api_neither_publication_nor_init_proceeds() {
        use toolkit::gts_publication::GtsPublicationCapability as _;

        let config: Arc<dyn ConfigProvider> = Arc::new(StartupConfig {
            account_management: json!({ "config": {} }),
        });
        let hub = Arc::new(ClientHub::new());
        let authz: Arc<dyn AuthZResolverApi> = Arc::new(PermitAllAuthz);
        hub.register::<dyn AuthZResolverApi>(authz);
        let tenant: Arc<dyn types_registry_sdk::TypesRegistryApi> =
            Arc::new(types_registry_sdk::testing_platform::MockTypesRegistry::new());
        hub.register::<dyn types_registry_sdk::TypesRegistryApi>(tenant);
        // AM's own init needs Resource Group, which reads RG types through the
        // tenant API registered above.
        resource_group::gear::ResourceGroup::default()
            .init(&context(
                "resource-group",
                Arc::clone(&config),
                Arc::clone(&hub),
                migrated_sqlite(resource_group::infra::storage::migrations::Migrator::migrations())
                    .await,
            ))
            .await
            .expect("Resource Group init");
        let gear = AccountManagementGear::default();

        let err = toolkit::gts_publication::PreparedGtsPublication::prepare(
            gear.descriptor(),
            config.as_ref(),
            &hub,
        )
        .err()
        .expect("no platform API to publish to");
        assert!(
            matches!(
                err,
                toolkit::gts_publication::GtsPublicationError::Backend { .. }
            ),
            "got: {err:#}"
        );

        let manifest = gear
            .descriptor()
            .build_gts_manifest(config.as_ref())
            .expect("manifest");
        let ctx = context(
            "account-management",
            config,
            hub,
            migrated_sqlite(crate::Migrator::migrations()).await,
        )
        .with_gts_publication_manifest_for_test(Arc::new(manifest));
        let err = gear.init(&ctx).await.expect_err("no platform API");
        assert!(format!("{err:#}").contains("platform API"), "got: {err:#}");
    }

    #[tokio::test]
    async fn full_init_registers_and_validates_root_without_a_yaml_seed() {
        let config: Arc<dyn ConfigProvider> = Arc::new(StartupConfig {
            account_management: json!({
                "config": {
                    "root_tenant_type": {
                        "gts_id": ROOT_TENANT_TYPE,
                        "idp_provisioning": false
                    },
                    "bootstrap": {
                        "root_id": "00000000-df51-5b42-9538-d2b56b7ee953",
                        "root_name": "platform-root",
                        "strict": true
                    }
                }
            }),
        });
        let hub = Arc::new(ClientHub::new());
        let authz: Arc<dyn AuthZResolverApi> = Arc::new(PermitOwnTenantAuthz);
        hub.register::<dyn AuthZResolverApi>(authz);

        // Seed declarations only: AM must publish its own root type.
        let fake = Arc::new(MockTypesRegistry::new());
        fake.seed_inventory();
        fake.install(&hub);

        let registry = hub
            .get::<dyn PlatformTypesRegistryApi>()
            .expect("Types Registry platform API");
        let platform = PlatformSecurityContext::outbound_marker();
        let root_type = GtsTypeId::new(ROOT_TENANT_TYPE);
        assert!(
            registry
                .get_type_schema(&platform, &root_type, ReadOptions::default())
                .await
                .is_err(),
            "the test must not accidentally provide a YAML root seed"
        );

        // Initialize the actual Resource Group gear so AM resolves its normal
        // production dependencies.
        let resource_group_gear = resource_group::gear::ResourceGroup::default();
        let resource_group_ctx = context(
            "resource-group",
            Arc::clone(&config),
            Arc::clone(&hub),
            migrated_sqlite(resource_group::infra::storage::migrations::Migrator::migrations())
                .await,
        );
        resource_group_gear
            .init(&resource_group_ctx)
            .await
            .expect("Resource Group init");

        // The runtime publishes AM's manifest first and awaits its admission:
        // the root is readable, with its materialized traits, before AM's `init`.
        let account_management_gear = AccountManagementGear::default();
        let descriptor = account_management_gear.descriptor();
        let manifest = Arc::new(
            descriptor
                .build_gts_manifest(config.as_ref())
                .expect("manifest"),
        );
        // AM itself publishes the user-group declarations the writes below
        // rely on (the seeded inventory would mask an omission).
        for id in [
            USER_GROUP_RG_TYPE_CODE,
            toolkit_gts::gts_id!("cf.core.rg.group_membership.v1~cf.core.am.user_group_member.v1~"),
        ] {
            assert!(
                manifest
                    .documents()
                    .iter()
                    .any(|(doc, _)| doc.as_ref() == id),
                "AM's manifest publishes {id}"
            );
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            toolkit::gts_publication::PreparedGtsPublication::bind(
                descriptor,
                Arc::clone(&manifest),
                toolkit::gts_publication::GtsPublicationOptions::default(),
                &hub,
            )
            .expect("platform API")
            .publish(
                &tokio_util::sync::CancellationToken::new(),
                Arc::new(|_: &str| {}),
            ),
        )
        .await
        .expect("admitted in time")
        .expect("admitted");
        let runtime_root = registry
            .get_type_schema(
                &platform,
                &root_type,
                ReadOptions {
                    projection: Projection::Select(FieldSelection::with(&[
                        EntityField::EffectiveTraits,
                        EntityField::ResolvedSchema,
                    ])),
                    ..ReadOptions::default()
                },
            )
            .await;

        let account_management_ctx = context(
            "account-management",
            config,
            Arc::clone(&hub),
            migrated_sqlite(crate::Migrator::migrations()).await,
        )
        .with_gts_publication_manifest_for_test(manifest);
        let loaded: crate::config::AccountManagementConfig = account_management_ctx
            .config_or_default()
            .expect("load AM startup config");
        assert_eq!(
            loaded
                .root_tenant_type
                .as_ref()
                .map(|cfg| cfg.gts_id.as_ref()),
            Some(ROOT_TENANT_TYPE)
        );
        account_management_gear
            .init(&account_management_ctx)
            .await
            .expect("AM init without a YAML root seed");
        let runtime_root = runtime_root.expect("admitted root type");
        assert_eq!(runtime_root.type_id.as_ref(), ROOT_TENANT_TYPE);
        assert_eq!(
            runtime_root.effective_traits,
            Some(json!({"allowed_parent_types": [], "idp_provisioning": false}))
        );
        assert!(
            runtime_root.resolved_schema.is_some(),
            "the root resolves against the seeded envelope"
        );

        // AM's published user-group declarations are the rule Resource Group
        // enforces on writes: a user group binds AM's membership schema,
        // which admits AM users and refuses other resource types.
        let rg = hub
            .get::<dyn resource_group_sdk::ResourceGroupClient>()
            .expect("Resource Group client");
        let caller = toolkit_security::SecurityContext::builder()
            .subject_id(uuid::Uuid::now_v7())
            .subject_tenant_id(uuid::Uuid::now_v7())
            .build()
            .expect("caller");
        let group = rg
            .create_group(
                &caller,
                resource_group_sdk::CreateGroupRequest::new(USER_GROUP_RG_TYPE_CODE, "admins"),
            )
            .await
            .expect("a root user group");
        rg.add_membership(&caller, group.id, USER_RESOURCE_TYPE, "user-1")
            .await
            .expect("an AM user joins a user group");
        let refused = rg
            .add_membership(&caller, group.id, USER_GROUP_RG_TYPE_CODE, "group-1")
            .await
            .expect_err("a user group is not a member type");
        assert_eq!(refused.status_code(), 400, "{refused:?}");
        let links = rg
            .list_memberships(&caller, &toolkit_odata::ODataQuery::default())
            .await
            .expect("list memberships");
        let links: Vec<_> = links
            .items
            .iter()
            .map(|m| (m.group_id, m.resource_type.as_str(), m.resource_id.as_str()))
            .collect();
        assert_eq!(links, [(group.id, USER_RESOURCE_TYPE, "user-1")]);
    }

    /// AM's init over the SDK registry fake and an AM database holding a
    /// platform root bound to another tenant type.
    async fn init_over_a_mismatched_root(strict: bool) -> (anyhow::Error, Arc<ClientHub>) {
        use sea_orm::ActiveValue;
        use toolkit_db::secure::secure_insert;

        use crate::infra::storage::entity::tenants;

        let config: Arc<dyn ConfigProvider> = Arc::new(StartupConfig {
            account_management: json!({
                "config": {
                    "root_tenant_type": {
                        "gts_id": ROOT_TENANT_TYPE,
                        "idp_provisioning": false
                    },
                    "bootstrap": {
                        "root_id": "00000000-df51-5b42-9538-d2b56b7ee953",
                        "root_name": "platform-root",
                        "strict": strict
                    }
                }
            }),
        });
        let hub = Arc::new(ClientHub::new());
        let authz: Arc<dyn AuthZResolverApi> = Arc::new(PermitAllAuthz);
        hub.register::<dyn AuthZResolverApi>(authz);
        let fake = Arc::new(MockTypesRegistry::new());
        fake.seed_inventory();
        fake.install(&hub);
        let resource_group_gear = resource_group::gear::ResourceGroup::default();
        resource_group_gear
            .init(&context(
                "resource-group",
                Arc::clone(&config),
                Arc::clone(&hub),
                migrated_sqlite(resource_group::infra::storage::migrations::Migrator::migrations())
                    .await,
            ))
            .await
            .expect("Resource Group init");

        let am_db = migrated_sqlite(crate::Migrator::migrations()).await;
        let provider = crate::infra::storage::repo_impl::AmDbProvider::new(am_db.clone());
        let now = time::OffsetDateTime::now_utc();
        secure_insert::<tenants::Entity>(
            tenants::ActiveModel {
                id: ActiveValue::Set(
                    uuid::Uuid::parse_str("00000000-df51-5b42-9538-d2b56b7ee953").expect("uuid"),
                ),
                parent_id: ActiveValue::Set(None),
                name: ActiveValue::Set("platform-root".to_owned()),
                status: ActiveValue::Set(
                    crate::domain::tenant::model::TenantStatus::Active.as_smallint(),
                ),
                self_managed: ActiveValue::Set(false),
                tenant_type_uuid: ActiveValue::Set(uuid::Uuid::nil()),
                depth: ActiveValue::Set(0),
                created_at: ActiveValue::Set(now),
                updated_at: ActiveValue::Set(now),
                deleted_at: ActiveValue::Set(None),
                retention_window_secs: ActiveValue::Set(None),
                claimed_by: ActiveValue::Set(None),
                claimed_at: ActiveValue::Set(None),
                terminal_failure_at: ActiveValue::Set(None),
            },
            &toolkit_db::secure::AccessScope::allow_all(),
            &provider.conn().expect("conn"),
        )
        .await
        .expect("seed a root bound to another tenant type");

        let error = AccountManagementGear::default()
            .init(&context(
                "account-management",
                config,
                Arc::clone(&hub),
                am_db,
            ))
            .await
            .expect_err("a root binding mismatch fails init");
        (error, hub)
    }

    #[tokio::test]
    async fn a_root_binding_mismatch_fails_before_any_registry_write() {
        for strict in [true, false] {
            let (error, hub) = init_over_a_mismatched_root(strict).await;

            assert!(
                format!("{error:#}").contains("root binding mismatch"),
                "strict={strict}: {error:#}"
            );
            let registry = hub
                .get::<dyn PlatformTypesRegistryApi>()
                .expect("Types Registry platform API");
            let read = registry
                .get_type_schema(
                    &PlatformSecurityContext::outbound_marker(),
                    &GtsTypeId::new(ROOT_TENANT_TYPE),
                    ReadOptions::default(),
                )
                .await;
            assert!(
                matches!(read, Err(CanonicalError::NotFound { .. })),
                "strict={strict}: no root schema was written, got {read:?}"
            );
        }
    }
}

/// AM and Resource Group restarted over their SQLite files while the SDK
/// registry fake retains publications between AM incarnations.
mod restart_tests {
    use std::sync::{Arc, OnceLock};

    use async_trait::async_trait;
    use authz_resolver_sdk::{
        AuthZResolverApi,
        models::{EvaluationRequest, EvaluationResponse, EvaluationResponseContext},
    };
    use sea_orm::ActiveValue;
    use sea_orm_migration::{MigrationTrait, MigratorTrait};
    use serde_json::{Value, json};
    use tenant_resolver_sdk::TenantId;
    use tokio_util::sync::CancellationToken;
    use toolkit::contracts::RunnableCapability;
    use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};
    use toolkit_canonical_errors::CanonicalError;
    use toolkit_db::migration_runner::run_migrations_for_testing;
    use toolkit_db::outbox::Outbox;
    use toolkit_db::secure::{AccessScope, secure_insert};
    use toolkit_db::{ConnectOpts, DBProvider, Db, connect_db};
    use toolkit_security::{PlatformSecurityContext, SecurityContext};
    use types_registry_sdk::testing_platform::MockTypesRegistry;
    use types_registry_sdk::{
        EntityField, FieldSelection, GtsTypeId, Origin, PlatformTypesRegistryApi,
        PlatformTypesRegistryApiExt, Projection, ReadOptions, TypeSchema,
    };
    use uuid::Uuid;

    use super::ROOT_TENANT_TYPE;
    use crate::gear::AccountManagementGear;
    use crate::infra::storage::entity::tenants;

    const ROOT_ID: &str = "00000000-df51-5b42-9538-d2b56b7ee953";

    struct Configs {
        account_management: Value,
    }

    impl ConfigProvider for Configs {
        fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
            (gear_name == "account-management").then_some(&self.account_management)
        }
    }

    struct PermitAllAuthz;

    #[async_trait]
    impl AuthZResolverApi for PermitAllAuthz {
        async fn evaluate(
            &self,
            _ctx: PlatformSecurityContext,
            _request: EvaluationRequest,
        ) -> Result<EvaluationResponse, CanonicalError> {
            Ok(EvaluationResponse {
                decision: true,
                context: EvaluationResponseContext::default(),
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

    /// AM/RG storage and the registry state retained across AM restarts.
    struct DataRoot {
        directory: tempfile::TempDir,
        registry: Arc<MockTypesRegistry>,
    }

    /// One AM incarnation; every test shuts its background tasks down.
    struct Booted {
        hub: Arc<ClientHub>,
        am_db: Db,
        am: Arc<toolkit::lifecycle::WithLifecycle<AccountManagementGear>>,
        /// What the runtime does for AM: publication until admitted, `init`,
        /// `post_init`, then `start` and `wait_ready`. Taken by
        /// [`startup_settled`].
        startup: std::sync::Mutex<Option<tokio::task::JoinHandle<anyhow::Result<()>>>>,
        /// The outbox of user groups that `init` has started. `serve` takes the
        /// handle, so it is not in the gear any more.
        outbox: Arc<OnceLock<Arc<Outbox>>>,
        cancel: CancellationToken,
    }

    impl DataRoot {
        fn new() -> Self {
            let registry = Arc::new(MockTypesRegistry::new());
            registry.seed_inventory();
            Self {
                directory: tempfile::tempdir().expect("temp dir"),
                registry,
            }
        }

        async fn database(&self, file: &str, migrations: Vec<Box<dyn MigrationTrait>>) -> Db {
            let dsn = format!(
                "sqlite://{}?mode=rwc",
                self.directory.path().join(file).display()
            );
            let db = connect_db(
                &dsn,
                ConnectOpts {
                    max_conns: Some(4),
                    ..Default::default()
                },
            )
            .await
            .expect("connect SQLite file");
            run_migrations_for_testing(&db, migrations)
                .await
                .expect("apply gear migrations");
            db
        }

        /// Install the SDK registry fake, initialize RG, then publish and start AM.
        async fn boot(&self, am_config: Value) -> anyhow::Result<Booted> {
            self.boot_into(Arc::new(ClientHub::new()), am_config).await
        }

        /// [`Self::boot`] over `hub`, which a failed boot leaves to inspect.
        async fn boot_into(&self, hub: Arc<ClientHub>, am_config: Value) -> anyhow::Result<Booted> {
            let booted = self.start_into(hub, am_config).await?;
            match startup_settled(&booted).await {
                Ok(()) => Ok(booted),
                Err(error) => {
                    booted.shutdown().await;
                    Err(error)
                }
            }
        }

        /// [`Self::boot_into`] up to starting AM's startup, without awaiting it.
        async fn start_into(
            &self,
            hub: Arc<ClientHub>,
            am_config: Value,
        ) -> anyhow::Result<Booted> {
            let config: Arc<dyn ConfigProvider> = Arc::new(Configs {
                account_management: json!({ "config": am_config }),
            });
            let authz: Arc<dyn AuthZResolverApi> = Arc::new(PermitAllAuthz);
            hub.register::<dyn AuthZResolverApi>(authz);

            self.registry.install(&hub);

            let rg_db = self
                .database(
                    "resource_group.db",
                    resource_group::infra::storage::migrations::Migrator::migrations(),
                )
                .await;
            resource_group::gear::ResourceGroup::default()
                .init(&Self::context("resource-group", &config, &hub, rg_db))
                .await?;

            let am_db = self
                .database("account_management.db", crate::Migrator::migrations())
                .await;
            let am_ctx = Self::context("account-management", &config, &hub, am_db.clone());
            let am = Arc::new(AccountManagementGear::default().into_gear());
            let cancel = CancellationToken::new();
            let outbox = Arc::new(OnceLock::new());
            let booted = Booted {
                hub: Arc::clone(&hub),
                am_db,
                am: Arc::clone(&am),
                startup: std::sync::Mutex::new(None),
                outbox: Arc::clone(&outbox),
                cancel: cancel.clone(),
            };
            *booted.startup.lock().expect("startup lock") = Some(tokio::spawn(async move {
                // What the runtime does for AM: publish its manifest until
                // admitted, then `init` with the admitted manifest, `post_init`
                // and `start`; then wait for its `ReadySignal` (or `serve`
                // ending).
                use toolkit::gts_publication::GtsPublicationCapability as _;
                let descriptor = am.inner().descriptor();
                let manifest = Arc::new(descriptor.build_gts_manifest(config.as_ref())?);
                toolkit::gts_publication::PreparedGtsPublication::bind(
                    descriptor,
                    Arc::clone(&manifest),
                    toolkit::gts_publication::GtsPublicationOptions::default(),
                    &hub,
                )?
                .publish(&cancel, Arc::new(|_: &str| {}))
                .await?;
                let am_ctx = am_ctx.with_gts_publication_manifest_for_test(manifest);
                am.inner().init(&am_ctx).await?;
                if let Some(pipeline) = &*am.inner().user_group_outbox.lock() {
                    outbox.get_or_init(|| Arc::clone(pipeline.outbox()));
                }
                am.inner().post_init(&am_ctx).await?;
                am.start(cancel.clone()).await?;
                loop {
                    match am.status() {
                        toolkit::lifecycle::Status::Running => return Ok(()),
                        toolkit::lifecycle::Status::Stopped => {
                            anyhow::bail!("account-management: serve ended before ready")
                        }
                        _ => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                    }
                }
            }));
            Ok(booted)
        }

        fn context(
            gear_name: &'static str,
            config: &Arc<dyn ConfigProvider>,
            hub: &Arc<ClientHub>,
            db: Db,
        ) -> GearCtx {
            GearCtx::new(
                gear_name,
                Uuid::new_v4(),
                Arc::clone(config),
                Arc::clone(hub),
                CancellationToken::new(),
            )
            .with_db(DBProvider::new(db))
        }
    }

    /// Await AM's startup: `Ok` once AM is initialized, started and ready, `Err`
    /// with its failure.
    async fn startup_settled(booted: &Booted) -> anyhow::Result<()> {
        // The guard is a temporary of this statement: it is dropped before the await.
        let startup = booted
            .startup
            .lock()
            .expect("startup lock")
            .take()
            .ok_or_else(|| anyhow::anyhow!("startup already awaited"))?;
        tokio::time::timeout(std::time::Duration::from_secs(60), startup)
            .await
            .map_err(|_| anyhow::anyhow!("startup never settled"))??
    }

    impl Booted {
        /// Stop AM's background tasks; the SDK registry has no worker to drain.
        async fn shutdown(mut self) {
            self.cancel.cancel();
            // Owned: no lock to take, and a poisoned value is still aborted.
            let startup = self
                .startup
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(startup) = startup.take() {
                startup.abort();
            }
            self.am
                .stop(CancellationToken::new())
                .await
                .expect("AM stop");
        }

        async fn root(&self, type_id: &str) -> Result<TypeSchema, CanonicalError> {
            self.hub
                .get::<dyn PlatformTypesRegistryApi>()
                .expect("platform API")
                .get_type_schema(
                    &PlatformSecurityContext::outbound_marker(),
                    &GtsTypeId::new(type_id),
                    ReadOptions {
                        projection: Projection::Select(FieldSelection::with(&[
                            EntityField::Origin,
                            EntityField::EffectiveTraits,
                        ])),
                        ..ReadOptions::default()
                    },
                )
                .await
        }
    }

    /// The AM tenant-resolver plugin's instance identifier.
    fn tr_instance_id() -> types_registry_sdk::GtsInstanceId {
        tenant_resolver_sdk::TenantResolverPluginSpecV1::gts_make_instance_id(
            "cf.builtin.account_management_tenant_resolver.plugin.v1",
        )
    }

    /// The stored AM tenant-resolver plugin instance's revision and
    /// document, if any.
    async fn tr_instance(booted: &Booted) -> Option<(u64, Value)> {
        let read = booted
            .hub
            .get::<dyn PlatformTypesRegistryApi>()
            .expect("platform API")
            .get_instance(
                &PlatformSecurityContext::outbound_marker(),
                &tr_instance_id(),
                ReadOptions {
                    projection: Projection::Select(FieldSelection::with(&[
                        EntityField::Origin,
                        EntityField::Content,
                    ])),
                    ..ReadOptions::default()
                },
            )
            .await;
        match read {
            Ok(instance) => match instance.origin {
                Some(Origin::Managed {
                    resource_version, ..
                }) => Some((
                    resource_version,
                    instance.content.expect("selected content"),
                )),
                other => panic!("a managed origin, got {other:?}"),
            },
            Err(CanonicalError::NotFound { .. }) => None,
            Err(error) => panic!("instance read failed: {error:?}"),
        }
    }

    /// The stored AM tenant-resolver plugin instance's revision, if any.
    async fn tr_instance_revision(booted: &Booted) -> Option<u64> {
        tr_instance(booted).await.map(|(revision, _)| revision)
    }

    fn resource_version(schema: &TypeSchema) -> u64 {
        match schema.origin {
            Some(Origin::Managed {
                resource_version, ..
            }) => resource_version,
            ref other => panic!("a managed origin, got {other:?}"),
        }
    }

    fn am_config(root_type: &str, idp_provisioning: bool, tr_plugin_enabled: bool) -> Value {
        json!({
            "root_tenant_type": { "gts_id": root_type, "idp_provisioning": idp_provisioning },
            "tr_plugin": { "enabled": tr_plugin_enabled, "priority": 0 },
        })
    }

    /// AM with its tenant-resolver plugin enabled at `priority`.
    fn tr_plugin_config(priority: i16) -> Value {
        json!({
            "root_tenant_type": { "gts_id": ROOT_TENANT_TYPE, "idp_provisioning": false },
            "tr_plugin": { "enabled": true, "priority": priority },
        })
    }

    #[tokio::test]
    async fn an_equal_restart_keeps_the_root_revision_and_an_allowed_change_converges() {
        let data = DataRoot::new();

        let first = data
            .boot(am_config(ROOT_TENANT_TYPE, false, false))
            .await
            .expect("first boot");
        let admitted = resource_version(&first.root(ROOT_TENANT_TYPE).await.expect("root"));
        first.shutdown().await;

        let equal = data
            .boot(am_config(ROOT_TENANT_TYPE, false, false))
            .await
            .expect("equal restart");
        let root = equal.root(ROOT_TENANT_TYPE).await.expect("root");
        assert_eq!(
            resource_version(&root),
            admitted,
            "an equal restart writes nothing"
        );
        equal.shutdown().await;

        let changed = data
            .boot(am_config(ROOT_TENANT_TYPE, true, false))
            .await
            .expect("idp_provisioning may change");
        let root = changed.root(ROOT_TENANT_TYPE).await.expect("root");
        assert!(
            resource_version(&root) > admitted,
            "the change is a new revision"
        );
        assert_eq!(
            root.effective_traits,
            Some(json!({"allowed_parent_types": [], "idp_provisioning": true}))
        );
        changed.shutdown().await;
    }

    #[tokio::test]
    async fn a_custom_root_type_is_published() {
        let custom = toolkit_gts::gts_id!("cf.core.am.tenant_type.v1~acme.core.am.platform.v1~");
        let data = DataRoot::new();
        let booted = data
            .boot(am_config(custom, false, false))
            .await
            .expect("AM publishes the configured custom root");
        let root = booted.root(custom).await.expect("published custom root");
        assert_eq!(root.type_id.as_ref(), custom);
        booted.shutdown().await;
    }

    #[tokio::test]
    async fn a_refused_root_publication_fails_before_am_init() {
        let data = DataRoot::new();
        data.registry.reject(
            ROOT_TENANT_TYPE,
            types_registry_sdk::AdmissionFailureReason::InvalidSchema,
        );
        let hub = Arc::new(ClientHub::new());
        let error = data
            .boot_into(Arc::clone(&hub), am_config(ROOT_TENANT_TYPE, false, false))
            .await
            .err()
            .expect("the registry refused AM's root");
        assert!(format!("{error:#}").contains(ROOT_TENANT_TYPE), "{error:#}");
        assert!(
            hub.try_get_local::<dyn account_management_sdk::AccountManagementClient>()
                .is_none(),
            "AM must not initialize after a refused root publication"
        );
    }

    /// The tenant-resolver core over `booted`'s hub, reading a tenant.
    async fn resolve_root(booted: &Booted) -> Result<tenant_resolver_sdk::TenantInfo, String> {
        let service = tenant_resolver::domain::Service::new(
            Arc::clone(&booted.hub),
            "constructorfabric".to_owned(),
        );
        let ctx = SecurityContext::builder()
            .subject_id(Uuid::from_u128(0xCAFE))
            .subject_tenant_id(Uuid::parse_str(ROOT_ID).expect("uuid"))
            .build()
            .expect("ctx");
        service
            .get_tenant(&ctx, TenantId(Uuid::parse_str(ROOT_ID).expect("uuid")))
            .await
            .map_err(|error| format!("{error:?}"))
    }

    async fn seed_root(booted: &Booted) {
        let now = time::OffsetDateTime::now_utc();
        let provider = crate::infra::storage::repo_impl::AmDbProvider::new(booted.am_db.clone());
        secure_insert::<tenants::Entity>(
            tenants::ActiveModel {
                id: ActiveValue::Set(Uuid::parse_str(ROOT_ID).expect("uuid")),
                parent_id: ActiveValue::Set(None),
                name: ActiveValue::Set("platform-root".to_owned()),
                status: ActiveValue::Set(
                    crate::domain::tenant::model::TenantStatus::Active.as_smallint(),
                ),
                self_managed: ActiveValue::Set(false),
                tenant_type_uuid: ActiveValue::Set(
                    gts::GtsId::try_new(ROOT_TENANT_TYPE)
                        .expect("valid id")
                        .to_uuid(),
                ),
                depth: ActiveValue::Set(0),
                created_at: ActiveValue::Set(now),
                updated_at: ActiveValue::Set(now),
                deleted_at: ActiveValue::Set(None),
                retention_window_secs: ActiveValue::Set(None),
                claimed_by: ActiveValue::Set(None),
                claimed_at: ActiveValue::Set(None),
                terminal_failure_at: ActiveValue::Set(None),
            },
            &AccessScope::allow_all(),
            &provider.conn().expect("conn"),
        )
        .await
        .expect("seed the platform root");
    }

    #[tokio::test]
    async fn the_am_tenant_resolver_plugin_serves_when_enabled_and_is_skipped_when_disabled() {
        let data = DataRoot::new();

        let enabled = data
            .boot(am_config(ROOT_TENANT_TYPE, false, true))
            .await
            .expect("enabled boot");
        seed_root(&enabled).await;
        let info = resolve_root(&enabled)
            .await
            .expect("AM serves the tenant query");
        assert_eq!(info.tenant_type.as_deref(), Some(ROOT_TENANT_TYPE));
        let published = tr_instance_revision(&enabled)
            .await
            .expect("the enabled plugin published its instance");
        enabled.shutdown().await;

        // The instance published by the first boot is still stored; the
        // disabled plugin registers no backend, so nothing selects it.
        let disabled = data
            .boot(am_config(ROOT_TENANT_TYPE, false, false))
            .await
            .expect("disabled boot");
        let error = resolve_root(&disabled)
            .await
            .expect_err("no running plugin");
        assert!(error.contains("PluginNotFound"), "{error}");
        assert_eq!(
            tr_instance_revision(&disabled).await,
            Some(published),
            "disabling neither deletes nor rewrites the stored instance"
        );
        disabled.shutdown().await;

        let again = data
            .boot(am_config(ROOT_TENANT_TYPE, false, true))
            .await
            .expect("re-enabled boot");
        let info = resolve_root(&again)
            .await
            .expect("re-enabled AM serves again");
        assert_eq!(info.id.0, Uuid::parse_str(ROOT_ID).expect("uuid"));
        assert_eq!(
            tr_instance_revision(&again).await,
            Some(published),
            "re-enabling with the same instance writes nothing"
        );
        again.shutdown().await;
    }

    /// The running gear sweeps the user deletions of an earlier process. This
    /// deployment has no identity provider, so nobody can say what became of
    /// the pending one.
    #[tokio::test]
    async fn a_restart_goes_on_with_the_user_deletions_that_have_stopped() {
        use crate::domain::user::pending_deprovision::{DeletionPhase, SETTLE_AFTER};
        use crate::infra::storage::entity::pending_user_deprovisions as deletions;
        use sea_orm::EntityTrait;
        use toolkit_db::secure::SecureEntityExt;

        let data = DataRoot::new();
        let config = || am_config(ROOT_TENANT_TYPE, false, false);
        let before = data.boot(config()).await.expect("first boot");
        seed_root(&before).await;
        let long_ago = time::OffsetDateTime::now_utc() - 2 * SETTLE_AFTER;
        let pending = Uuid::from_u128(1);
        for (user_id, phase) in [
            (pending, DeletionPhase::Pending),
            (Uuid::from_u128(2), DeletionPhase::Completed),
        ] {
            let deletion = deletions::ActiveModel {
                tenant_id: ActiveValue::Set(Uuid::parse_str(ROOT_ID).expect("uuid")),
                user_id: ActiveValue::Set(user_id),
                created_at: ActiveValue::Set(long_ago),
                state: ActiveValue::Set(phase.as_smallint()),
                attempt_id: ActiveValue::Set(None),
                actor_id: ActiveValue::Set(None),
                actor_type: ActiveValue::Set(None),
                actor_tenant_id: ActiveValue::Set(None),
                correlation_id: ActiveValue::Set(None),
                updated_at: ActiveValue::Set(long_ago),
                confirmed_at: ActiveValue::Set(Some(long_ago)),
            };
            let conn = before.am_db.conn().expect("conn");
            secure_insert::<deletions::Entity>(deletion, &AccessScope::allow_all(), &conn)
                .await
                .expect("insert a deletion");
        }
        before.shutdown().await;

        let after = data.boot(config()).await.expect("restart");

        let swept = async {
            loop {
                let conn = after.am_db.conn().expect("conn");
                let left = deletions::Entity::find()
                    .secure()
                    .scope_with(&AccessScope::allow_all())
                    .all(&conn)
                    .await
                    .expect("read the deletions");
                // The pass takes the pending one last and puts it at the end.
                if left.iter().all(|deletion| deletion.updated_at > long_ago) {
                    return left;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        let left = tokio::time::timeout(std::time::Duration::from_secs(30), swept)
            .await
            .expect("the sweep runs in time");
        let left: Vec<_> = left.iter().map(|row| (row.user_id, row.state)).collect();
        assert_eq!(left, [(pending, DeletionPhase::Pending.as_smallint())]);
        after.shutdown().await;
    }

    /// A restart under a changed plugin spec revises the stored instance:
    /// the revision advances and the stored document carries the new
    /// priority, where the legacy registration refused a different spec.
    #[tokio::test]
    async fn a_restart_with_a_changed_priority_revises_the_instance() {
        let data = DataRoot::new();

        let first = data.boot(tr_plugin_config(0)).await.expect("first boot");
        let (published, content) = tr_instance(&first).await.expect("published");
        assert_eq!(content["priority"], json!(0));
        first.shutdown().await;

        let changed = data
            .boot(tr_plugin_config(5))
            .await
            .expect("a changed priority is a revision");
        let (revised, content) = tr_instance(&changed).await.expect("stored");
        assert!(revised > published, "{revised} after {published}");
        assert_eq!(content["priority"], json!(5));
        changed.shutdown().await;
    }

    /// A refused publication fails AM's `startup` task naming the instance, and no
    /// tenant-resolver plugin backend is bound for it.
    #[tokio::test]
    async fn a_refused_publication_fails_boot_and_binds_no_backend() {
        let data = DataRoot::new();
        let first = data.boot(tr_plugin_config(0)).await.expect("first boot");
        let (revision, _) = tr_instance(&first).await.expect("published");
        delete_tr_instance(&first, revision).await;
        first.shutdown().await;

        // A revision of a deleted entity is refused (`EntityDeleted`).
        let hub = Arc::new(ClientHub::new());
        let error = data
            .boot_into(Arc::clone(&hub), tr_plugin_config(5))
            .await
            .err()
            .expect("a refused publication fails startup");
        let message = format!("{error:#}");
        assert!(message.contains(tr_instance_id().as_ref()), "{message}");
        assert!(message.contains("entity_deleted"), "{message}");
        assert!(
            hub.try_get_scoped::<dyn tenant_resolver_sdk::TenantResolverPluginClient>(
                &toolkit::client_hub::ClientScope::gts_id(tr_instance_id().as_ref()),
            )
            .is_none(),
            "no backend is bound for a refused instance"
        );
    }

    /// A required `IdP` plugin that is not there goes through the bootstrap
    /// saga's own policy, as before the GTS barrier: after `idp_wait_timeout`
    /// a strict bootstrap fails `serve`, a non-strict one proceeds without a
    /// root. Nothing waits for the plugin outside the saga.
    #[tokio::test]
    async fn a_missing_required_idp_plugin_reaches_the_bootstrap_policy() {
        for strict in [true, false] {
            let data = DataRoot::new();
            let config = json!({
                "root_tenant_type": { "gts_id": ROOT_TENANT_TYPE, "idp_provisioning": false },
                "idp": { "required": true, "vendor": "cf" },
                "bootstrap": {
                    "root_id": ROOT_ID,
                    "root_name": "platform-root",
                    "strict": strict,
                    "idp_wait_timeout": "1s",
                    "idp_retry_backoff_initial": "100ms",
                    "idp_retry_backoff_max": "200ms",
                },
            });
            let booted = data
                .start_into(Arc::new(ClientHub::new()), config)
                .await
                .expect("init");

            let settled = startup_settled(&booted).await;
            if strict {
                assert!(settled.is_err(), "strict: serve fails, it does not wait");
                assert_eq!(booted.am.status(), toolkit::lifecycle::Status::Stopped);
            } else {
                settled.expect("non-strict: serve proceeds");
                assert_eq!(booted.am.status(), toolkit::lifecycle::Status::Running);
            }
            let repo = crate::infra::storage::repo_impl::TenantRepoImpl::new(Arc::new(
                crate::infra::storage::repo_impl::AmDbProvider::new(booted.am_db.clone()),
            ));
            assert!(
                crate::domain::tenant::TenantRepo::find_platform_root(
                    &repo,
                    &AccessScope::allow_all()
                )
                .await
                .expect("read")
                .is_none(),
                "strict={strict}: no root without the IdP"
            );
            booted.shutdown().await;
        }
    }

    /// Deletes the stored AM tenant-resolver plugin instance at `revision`
    /// and waits for the deletion to complete.
    async fn delete_tr_instance(booted: &Booted, revision: u64) {
        let registry = booted
            .hub
            .get::<dyn PlatformTypesRegistryApi>()
            .expect("platform API");
        let ctx = PlatformSecurityContext::outbound_marker();
        let accepted = registry
            .delete_entities(
                &ctx,
                types_registry_sdk::IdempotencyKey::new("delete-am-tr-instance").expect("key"),
                types_registry_sdk::DeleteEntitiesRequest {
                    items: vec![types_registry_sdk::DeleteItem {
                        key: types_registry_sdk::EntityKey::from(
                            types_registry_sdk::GtsId::try_new(tr_instance_id().as_ref())
                                .expect("valid id"),
                        ),
                        expected_resource_version: revision,
                    }],
                    dry_run: false,
                    publisher: types_registry_sdk::PublisherContext {
                        name: "test".to_owned(),
                        version: "0.0.0".parse().expect("version"),
                    },
                },
            )
            .await
            .expect("deletion accepted");
        for _ in 0..200 {
            let operation = registry
                .get_operation(&ctx, accepted.operation_id)
                .await
                .expect("operation");
            if let types_registry_sdk::Operation::Deletion(done) = &operation
                && done.status == types_registry_sdk::OperationStatus::Completed
            {
                assert!(
                    matches!(
                        done.items[0].outcome,
                        types_registry_sdk::DeletionOutcome::Succeeded { .. }
                    ),
                    "{:?}",
                    done.items[0].outcome
                );
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("the deletion did not complete");
    }

    // ---- User groups -----------------------------------------------------

    /// The runtime calls `init` first. Without it there is no mode to check, and
    /// the gear must not go on as if there were.
    #[tokio::test]
    async fn post_init_before_init_fails() {
        let config: Arc<dyn ConfigProvider> = Arc::new(Configs {
            account_management: json!({ "config": {} }),
        });
        let db = DataRoot::new()
            .database("account_management.db", crate::Migrator::migrations())
            .await;
        let ctx = DataRoot::context(
            "account-management",
            &config,
            &Arc::new(ClientHub::new()),
            db,
        );

        let err = AccountManagementGear::default()
            .post_init(&ctx)
            .await
            .expect_err("init has not run");

        assert!(err.to_string().contains("not initialized"), "{err:#}");
    }

    /// The registry checks the instance of a grant authority against this type.
    #[test]
    fn am_publishes_the_type_of_the_grant_guard() {
        use toolkit::gts_publication::GtsPublicationCapability as _;

        let config = Configs {
            account_management: json!({ "config": {} }),
        };
        let manifest = AccountManagementGear::default()
            .descriptor()
            .build_gts_manifest(&config)
            .expect("manifest");

        let guard = <account_management_sdk::UserGroupGrantGuardSpecV1 as gts::GtsSchema>::TYPE_ID;
        assert!(
            manifest
                .documents()
                .iter()
                .any(|(id, _)| id.as_ref() == guard)
        );
    }

    /// The outbox of user groups that this gear has started.
    fn outbox_of(booted: &Booted) -> Arc<Outbox> {
        let outbox = booted.outbox.get();
        Arc::clone(outbox.expect("init starts the outbox"))
    }

    /// A pipeline that runs keeps the subscriber waiting for its event. One that
    /// has stopped, or was dropped, says that it cannot answer any more.
    async fn assert_stopped(outbox: &Outbox) {
        let delivery = outbox.subscribe("no-such-event").expect("subscribe");
        let answer =
            tokio::time::timeout(std::time::Duration::from_secs(10), delivery.completion());
        assert!(answer.await.expect("the outbox still runs").is_none());
    }

    #[tokio::test]
    async fn the_running_gear_delivers_audit_events_until_it_stops() {
        use crate::domain::user_group::audit::{AuditLine, GroupAuditEvent, Operation};
        use crate::infra::user_group::outbox::AUDIT_QUEUE;

        let data = DataRoot::new();
        let booted = data
            .boot(am_config(ROOT_TENANT_TYPE, false, false))
            .await
            .expect("boot");
        let outbox = outbox_of(&booted);
        let (nobody, operation) = (SecurityContext::anonymous(), Operation::CreateGroup);
        let event = GroupAuditEvent::new(&nobody, operation, Uuid::nil(), None);
        let record = toolkit_db::outbox::Record::to(AUDIT_QUEUE, 0)
            .payload(
                serde_json::to_vec(&AuditLine::from(event)).expect("JSON"),
                "application/json",
            )
            .trace("audit-event")
            .build()
            .expect("record");
        let delivery = outbox.subscribe("audit-event").expect("subscribe");

        let conn = booted.am_db.conn().expect("conn");
        outbox.enqueue(&conn, record).await.expect("enqueue").fire();

        let delivered =
            tokio::time::timeout(std::time::Duration::from_secs(20), delivery.completion())
                .await
                .expect("delivered in time")
                .expect("the pipeline runs");
        assert_eq!((delivered.entities, delivered.failures), (1, 0));
        booted.shutdown().await;
        assert_stopped(&outbox).await;
    }

    /// A client has hung up while its change waits in the database. The process
    /// stops only when the change is over, with its audit event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stop_waits_for_a_change_without_a_caller() {
        use crate::domain::user_group::model::{GroupName, NewUserGroup};
        use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};
        use crate::infra::storage::entity::user_groups;
        use crate::infra::storage::repo_impl::UserGroupRepoImpl;
        use sea_orm::EntityTrait;
        use toolkit_db::secure::{SecureDeleteExt, SecureEntityExt};

        let data = DataRoot::new();
        let config = am_config(ROOT_TENANT_TYPE, false, false);
        let booted = data.boot(config).await.expect("boot");
        seed_root(&booted).await;
        // SQLite has one writer at a time, and this one does not end.
        let (unlock, unlocked) = tokio::sync::oneshot::channel::<()>();
        let (locked, is_locked) = tokio::sync::oneshot::channel();
        let writer = tokio::spawn({
            let db = booted.am_db.clone();
            async move {
                let held = db.transaction_ref_mapped::<_, _, toolkit_db::DbError>(|tx| {
                    Box::pin(async move {
                        user_groups::Entity::delete_many()
                            .secure()
                            .scope_with(&AccessScope::allow_all())
                            .exec(tx)
                            .await
                            .expect("a write");
                        locked.send(()).expect("the test listens");
                        unlocked.await.expect("the test unlocks");
                        Ok(())
                    })
                });
                held.await.expect("commit");
            }
        });
        is_locked.await.expect("the writer has begun");
        let repo = booted.am.inner().repo.get().expect("init has run");
        let groups = UserGroupRepoImpl::new(Arc::clone(repo.provider()), outbox_of(&booted));
        let new = NewUserGroup {
            tenant_id: Uuid::parse_str(ROOT_ID).expect("uuid"),
            id: Uuid::new_v4(),
            name: GroupName::normalize("Night shift").expect("a valid name"),
        };
        let ctx = SecurityContext::anonymous();
        let record = ChangeRecord {
            event_id: Uuid::new_v4(),
            requested_by: (&ctx).into(),
            key: None,
        };
        let caller = tokio::spawn(async move {
            let everywhere = AccessScope::allow_all();
            groups.create(&everywhere, &new, &record).await.map(drop)
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        caller.abort();
        assert!(caller.await.expect_err("it waits").is_cancelled());

        let am_db = booted.am_db.clone();
        let mut stop = tokio::spawn(booted.shutdown());
        let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut stop).await;
        assert!(early.is_err(), "the change is not over");
        unlock.send(()).expect("the writer waits");
        writer.await.expect("the writer");

        stop.await.expect("the stop");
        let conn = am_db.conn().expect("conn");
        let groups = user_groups::Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .count(&conn)
            .await
            .expect("count");
        assert_eq!(groups, 1, "the change is made");
    }

    /// The runtime aborts `serve` when it needs too long to stop. The gear itself
    /// lives on, and must not keep the workers of the outbox alive with it.
    #[tokio::test]
    async fn an_aborted_gear_stops_the_outbox_too() {
        let data = DataRoot::new();
        let config = am_config(ROOT_TENANT_TYPE, false, false);
        let booted = data.boot(config).await.expect("boot");
        let outbox = outbox_of(&booted);
        let still_in_the_registry = booted.am.inner_arc();

        // The lifecycle aborts its task when it is dropped.
        drop(booted);

        assert_stopped(&outbox).await;
        drop(still_in_the_registry);
    }

    /// `serve` ends with an error here because the bootstrap fails, and AM never
    /// becomes ready.
    #[tokio::test]
    async fn a_failing_gear_stops_the_outbox_too() {
        let data = DataRoot::new();
        let config = json!({
            "root_tenant_type": { "gts_id": ROOT_TENANT_TYPE, "idp_provisioning": false },
            "idp": { "required": true, "vendor": "cf" },
            "bootstrap": {
                "root_id": ROOT_ID,
                "root_name": "platform-root",
                "strict": true,
                "idp_wait_timeout": "1s",
                "idp_retry_backoff_initial": "100ms",
                "idp_retry_backoff_max": "200ms",
            },
        });
        let booted = data
            .start_into(Arc::new(ClientHub::new()), config)
            .await
            .expect("init");

        startup_settled(&booted).await.expect_err("serve fails");

        assert_stopped(&outbox_of(&booted)).await;
        booted.shutdown().await;
    }

    #[tokio::test]
    async fn the_background_ticks_delete_expired_answers() {
        use crate::infra::storage::entity::user_group_operations;
        use sea_orm::EntityTrait;
        use toolkit_db::secure::SecureEntityExt;

        let data = DataRoot::new();
        let am_db = data
            .database("account_management.db", crate::Migrator::migrations())
            .await;
        let conn = am_db.conn().expect("conn");
        let now = time::OffsetDateTime::now_utc();
        secure_insert::<user_group_operations::Entity>(
            user_group_operations::ActiveModel {
                operation_id: ActiveValue::Set(Uuid::new_v4()),
                tenant_id: ActiveValue::Set(Uuid::nil()),
                group_id: ActiveValue::Set(Uuid::nil()),
                operation: ActiveValue::Set("user_group_create".to_owned()),
                target: ActiveValue::Set(String::new()),
                actor_id: ActiveValue::Set(Uuid::nil()),
                actor_type: ActiveValue::Set(None),
                actor_tenant_id: ActiveValue::Set(Uuid::nil()),
                correlation_id: ActiveValue::Set(None),
                replay_key: ActiveValue::Set(Some("key".to_owned())),
                payload_hash: ActiveValue::Set(Some(vec![0; 32])),
                state: ActiveValue::Set(1),
                outcome: ActiveValue::Set(None),
                response: ActiveValue::Set(None),
                monitor_id: ActiveValue::Set(None),
                created_at: ActiveValue::Set(now),
                updated_at: ActiveValue::Set(now),
                expires_at: ActiveValue::Set(Some(now)),
            },
            &AccessScope::allow_all(),
            &conn,
        )
        .await
        .expect("an expired answer");

        let booted = data
            .boot(am_config(ROOT_TENANT_TYPE, false, false))
            .await
            .expect("boot");

        let mut left = u64::MAX;
        for _ in 0..200 {
            left = user_group_operations::Entity::find()
                .secure()
                .scope_with(&AccessScope::allow_all())
                .count(&conn)
                .await
                .expect("count");
            if left == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(left, 0);
        booted.shutdown().await;
    }
}

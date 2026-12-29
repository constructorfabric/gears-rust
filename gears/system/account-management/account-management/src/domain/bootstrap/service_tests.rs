//! Unit tests for the platform-bootstrap saga.
//!
//! All tests run against in-memory fakes -- `FakeTenantRepo` for the
//! repository and `FakeIdpProvisioner` for the `IdP` plugin trait -- and
//! exercise the saga's classify / IdP-wait / finalize / compensate
//! branches without touching the DB or the network. Tests that need a
//! registry use [`StubTypesRegistry`] below: a `MockTypesRegistry`
//! holding the inventory and platform root tenant type used by type preflight.
//!
//! `tokio::time::pause()` is used wherever the saga's wait/backoff
//! envelope would otherwise stall the test on real wall-clock sleeps.
//! All durations in [`bootstrap_cfg`] are pinned to 1 second so the
//! deadline arithmetic remains trivial to reason about.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    reason = "test helpers"
)]

use super::*;
use crate::domain::metrics::counted;
use crate::domain::root_type::RootTypeConfig;
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::domain::tenant::test_support::{
    FakeDeprovisionOutcome, FakeIdpProvisioner, FakeOutcome, FakeTenantRepo, NextClaimOutcome,
};
use std::sync::Arc;
use time::OffsetDateTime;
use toolkit_gts::gts_id;
use uuid::Uuid;

const ROOT_ID_RAW: u128 = 0x100;
const TENANT_TYPE_UUID_RAW: u128 = 0xAA;
const ROOT_TENANT_TYPE: &str = gts_id!("cf.core.am.tenant_type.v1~cf.core.am.platform.v1~");

fn root_id() -> Uuid {
    Uuid::from_u128(ROOT_ID_RAW)
}

fn root_type_uuid() -> Uuid {
    gts::GtsId::try_new(ROOT_TENANT_TYPE)
        .expect("valid root type")
        .to_uuid()
}

fn epoch_ts() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("stable epoch")
}

fn root_type_cfg() -> RootTypeConfig {
    RootTypeConfig {
        gts_id: gts::GtsTypeId::new(ROOT_TENANT_TYPE),
        idp_provisioning: false,
    }
}

/// Pin every duration knob at 1 second so deadline arithmetic is
/// trivially explainable. Bootstrap defaults are 2-30s scale; the
/// saga retry-loop math is the same regardless of the absolute units.
fn bootstrap_cfg() -> BootstrapConfig {
    BootstrapConfig {
        root_id: root_id(),
        root_name: "platform-root".into(),
        root_tenant_type: Some(gts::GtsTypeId::new(ROOT_TENANT_TYPE)),
        root_tenant_type_idp_provisioning: Some(false),
        root_tenant_metadata: None,
        idp_wait_timeout: std::time::Duration::from_secs(1),
        idp_retry_backoff_initial: std::time::Duration::from_secs(1),
        idp_retry_backoff_max: std::time::Duration::from_secs(1),
        strict: false,
    }
}

fn seed_root(repo: &FakeTenantRepo, status: TenantStatus) {
    let now = epoch_ts();
    repo.insert_tenant_raw(TenantModel {
        id: root_id(),
        parent_id: None,
        name: "platform-root".into(),
        status,
        self_managed: false,
        tenant_type_uuid: root_type_uuid(),
        depth: 0,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    });
}

fn seeded_root(repo: &FakeTenantRepo) -> TenantModel {
    repo.find_by_id_unchecked(root_id()).expect("the root")
}

fn make_bootstrap(
    repo: Arc<FakeTenantRepo>,
    outcome: FakeOutcome,
) -> (Arc<FakeIdpProvisioner>, BootstrapService<FakeTenantRepo>) {
    let idp = Arc::new(FakeIdpProvisioner::new(outcome));
    let svc = BootstrapService::new(
        repo,
        idp.clone() as Arc<dyn IdpPluginClient>,
        bootstrap_cfg(),
        root_type_cfg(),
        Duration::ZERO,
    );
    (idp, svc)
}

/// The registry bootstrap preflight reads: see
/// [`bootstrap_registry`](crate::infra::types_registry::test_helpers::bootstrap_registry).
struct StubTypesRegistry;

impl StubTypesRegistry {
    fn arc() -> Arc<dyn PlatformTypesRegistryApi> {
        crate::infra::types_registry::test_helpers::bootstrap_registry()
    }
}

// ---------------------------------------------------------------------
// classify(): four-arm pattern match
// ---------------------------------------------------------------------

#[tokio::test]
async fn classify_no_root_yields_no_root() {
    let repo = Arc::new(FakeTenantRepo::new());
    let (_idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    let cls = svc
        .classify(&AccessScope::allow_all())
        .await
        .expect("classify must succeed on empty repo");
    assert!(matches!(cls, BootstrapClassification::NoRoot));
}

#[tokio::test]
async fn classify_active_root_yields_skip() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Active);
    let (_idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    let cls = svc.classify(&AccessScope::allow_all()).await.unwrap();
    let model = match cls {
        BootstrapClassification::ActiveRootExists(m) => m,
        other => panic!("expected ActiveRootExists, got {other:?}"),
    };
    assert_eq!(model.id, root_id());
    assert!(matches!(model.status, TenantStatus::Active));
}

#[tokio::test]
async fn classify_rejects_root_type_binding_drift() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Active);
    let now = epoch_ts();
    repo.insert_tenant_raw(TenantModel {
        id: root_id(),
        parent_id: None,
        name: "platform-root".into(),
        status: TenantStatus::Active,
        self_managed: false,
        tenant_type_uuid: Uuid::from_u128(TENANT_TYPE_UUID_RAW),
        depth: 0,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    });
    let (_idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);

    let error = svc
        .classify(&AccessScope::allow_all())
        .await
        .expect_err("root type drift must fail classification");

    assert!(
        matches!(error, DomainError::RootBindingMismatch { ref detail } if detail.contains("tenant_type_uuid")),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn classify_provisioning_root_yields_resume() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Provisioning);
    let (_idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    let cls = svc.classify(&AccessScope::allow_all()).await.unwrap();
    let model = match cls {
        BootstrapClassification::ProvisioningRootResume(m) => m,
        other => panic!("expected ProvisioningRootResume, got {other:?}"),
    };
    assert_eq!(model.id, root_id());
}

#[tokio::test]
async fn classify_suspended_root_is_binding_mismatch() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Suspended);
    let (_idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    let error = svc
        .classify(&AccessScope::allow_all())
        .await
        .expect_err("suspended root must be lifecycle-fatal");
    assert!(matches!(
        error,
        DomainError::RootBindingMismatch { ref detail }
            if detail.contains("lifecycle status `suspended`")
    ));
}

#[tokio::test]
async fn classify_deleted_root_is_binding_mismatch() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Deleted);
    let (_idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    let error = svc
        .classify(&AccessScope::allow_all())
        .await
        .expect_err("deleted root must be lifecycle-fatal");
    assert!(matches!(
        error,
        DomainError::RootBindingMismatch { ref detail }
            if detail.contains("lifecycle status `deleted`")
    ));
}

// ---------------------------------------------------------------------
// handle_provision_failure(): three SDK IdpProvisionFailure variants
// + the non-exhaustive wildcard arm. The Ambiguous arm is the
// behaviourally distinct one -- it MUST NOT compensate (the row stays
// in Provisioning so the reaper picks it up).
// ---------------------------------------------------------------------

#[tokio::test]
async fn handle_provision_failure_clean_compensates_and_returns_idp_unavailable() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Provisioning);
    let (_idp, svc) = make_bootstrap(repo.clone(), FakeOutcome::Ok);
    let scope = AccessScope::allow_all();

    let err = svc
        .handle_provision_failure(
            &scope,
            &seeded_root(&repo),
            IdpProvisionFailure::CleanFailure {
                detail: "fake clean".into(),
            },
        )
        .await;

    assert!(matches!(err, DomainError::IdpUnavailable { .. }));
    assert!(
        repo.find_by_id_unchecked(root_id()).is_none(),
        "CleanFailure must compensate (delete) the provisioning row"
    );
}

#[tokio::test]
#[tracing_test::traced_test]
async fn handle_provision_failure_clean_emits_warn_log_with_redacted_detail() {
    // `IdpProvisionFailure::CleanFailure` carries the provider's raw
    // `detail` which can include vendor SDK strings (hostnames, token-
    // bearing fragments, stack traces). The saga MUST surface a
    // triage breadcrumb via `tracing::warn!` on `am.idp` but the raw
    // detail MUST NOT reach the log channel — only its digest + length
    // (matching the Ambiguous and Unavailable arms).
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Provisioning);
    let (_idp, svc) = make_bootstrap(repo.clone(), FakeOutcome::Ok);
    let scope = AccessScope::allow_all();

    let _ = svc
        .handle_provision_failure(
            &scope,
            &seeded_root(&repo),
            IdpProvisionFailure::CleanFailure {
                detail: "fake clean detail string with secret-looking content".into(),
            },
        )
        .await;

    assert!(
        logs_contain("idp provision returned CleanFailure during bootstrap"),
        "CleanFailure arm MUST emit a warn-level log for triage"
    );
    assert!(
        logs_contain("detail_digest") && logs_contain("detail_len_chars"),
        "warn log MUST carry redacted digest + length, not raw provider detail"
    );
    assert!(
        !logs_contain("fake clean detail string with secret-looking content"),
        "raw provider detail MUST be redacted from structured logs"
    );
}

#[tokio::test]
async fn handle_provision_failure_ambiguous_keeps_row_returns_internal() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Provisioning);
    let (_idp, svc) = make_bootstrap(repo.clone(), FakeOutcome::Ok);
    let scope = AccessScope::allow_all();

    let err = svc
        .handle_provision_failure(
            &scope,
            &seeded_root(&repo),
            IdpProvisionFailure::Ambiguous {
                detail: "fake ambiguous".into(),
            },
        )
        .await;

    assert!(matches!(err, DomainError::Internal { .. }));
    assert!(
        repo.find_by_id_unchecked(root_id()).is_some(),
        "Ambiguous MUST NOT compensate -- the row stays in Provisioning so the reaper sweeps it on its next tick (FEATURE section 3 step 8.2)"
    );
}

#[tokio::test]
async fn handle_provision_failure_unsupported_compensates_returns_unsupported_op() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Provisioning);
    let (_idp, svc) = make_bootstrap(repo.clone(), FakeOutcome::Ok);
    let scope = AccessScope::allow_all();

    let err = svc
        .handle_provision_failure(
            &scope,
            &seeded_root(&repo),
            IdpProvisionFailure::UnsupportedOperation {
                detail: "fake unsupported".into(),
            },
        )
        .await;

    assert!(matches!(err, DomainError::UnsupportedOperation { .. }));
    assert!(
        repo.find_by_id_unchecked(root_id()).is_none(),
        "UnsupportedOperation must compensate the provisioning row"
    );
}

// ---------------------------------------------------------------------
// compensate(): swallow contract. A repo failure on the compensation
// path is logged and SWALLOWED so the bootstrap retry loop sees the
// original IdpUnavailable / UnsupportedOperation rather than a
// duplicate Internal stacked on top.
// ---------------------------------------------------------------------

#[tokio::test]
async fn compensate_swallows_fence_mismatch_when_a_peer_reaper_holds_the_claim() {
    // Saga compensation path uses fence `expected_claimed_by = None`
    // (the row was never reaper-claimed within this saga's window).
    // Seed a peer claim so the production fence in
    // `compensate_provisioning` rejects with `Conflict`. The saga
    // SHOULD log + swallow that error rather than propagate it.
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Provisioning);
    let peer_worker = Uuid::from_u128(0xDEAD_BEEF);
    repo.seed_claim(root_id(), peer_worker);
    let (_idp, svc) = make_bootstrap(repo.clone(), FakeOutcome::Ok);

    // We drive `compensate` indirectly through `handle_provision_failure`
    // (the `compensate` method itself is `async fn -> ()`, no return
    // value to assert against). The saga's outward error must still
    // be IdpUnavailable, with the row preserved because the
    // compensation fence rejected the delete.
    let err = svc
        .handle_provision_failure(
            &AccessScope::allow_all(),
            &seeded_root(&repo),
            IdpProvisionFailure::CleanFailure {
                detail: "fake clean".into(),
            },
        )
        .await;

    assert!(
        matches!(err, DomainError::IdpUnavailable { .. }),
        "outer error must remain IdpUnavailable; compensate() Conflict must be swallowed (got {err:?})"
    );
    assert!(
        repo.find_by_id_unchecked(root_id()).is_some(),
        "row stays put -- peer reaper still owns it, fence rejected the delete"
    );
}

// ---------------------------------------------------------------------
// run() happy paths -- three classifications resolve idempotently
// without touching the IdP retry loop.
// ---------------------------------------------------------------------

#[tokio::test]
async fn run_with_active_root_skips_idempotently() {
    // Idempotency contract (FEATURE §3): bootstrap on an already-
    // active root MUST NOT re-run the IdP step and MUST return the
    // existing row unchanged.
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Active);
    let (idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);

    let model = svc.run().await.expect("idempotent skip must succeed");
    assert_eq!(model.id, root_id());
    assert!(matches!(model.status, TenantStatus::Active));
    assert_eq!(
        idp.provision_call_count(),
        0,
        "idempotency: skip path must NOT call provision_tenant"
    );
}

#[tokio::test]
async fn run_with_suspended_root_returns_binding_mismatch_without_calling_idp() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root(&repo, TenantStatus::Suspended);
    let (idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);

    let err = svc.run().await.expect_err("Suspended root must fail-fast");
    assert!(matches!(err, DomainError::RootBindingMismatch { .. }));
    assert_eq!(
        idp.provision_call_count(),
        0,
        "invariant violation must NOT touch the IdP plugin"
    );
}

// ---------------------------------------------------------------------
// run() retry loop -- deadline arithmetic + IdpUnavailable retry.
// ---------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn run_exhausts_deadline_and_returns_idp_unavailable() {
    // NoRoot path: classify -> preflight -> wait -> loop. Every saga
    // attempt finishes with CleanFailure -> compensate -> IdpUnavailable.
    // tokio::time::pause() makes the per-iteration backoff sleep
    // advance virtual time. With `idp_wait_timeout = 1` and
    // `idp_retry_backoff_initial = 1`, the deadline check at
    // the start of the second iteration trips immediately after the
    // first sleep completes.
    let repo = Arc::new(FakeTenantRepo::new());
    let (idp, svc) = make_bootstrap(repo, FakeOutcome::CleanFailure);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    let err = svc
        .run()
        .await
        .expect_err("perpetual CleanFailure must exhaust the deadline");

    assert!(
        matches!(err, DomainError::IdpUnavailable { .. }),
        "expected IdpUnavailable, got {err:?}"
    );
    assert!(
        idp.provision_call_count() >= 1,
        "saga must have attempted provision_tenant at least once before timing out"
    );
}

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn run_with_provision_tenant_timeout_does_not_compensate() {
    // NoRoot path: saga inserts the Provisioning row, then awaits
    // `provision_tenant` inside `tokio::time::timeout_at(deadline, ...)`.
    // With `FakeOutcome::Hang` the provider never replies, so the
    // deadline trips and the saga falls into the `Err(_elapsed)`
    // branch in finalize() (service.rs `Err(_elapsed) =>` arm).
    //
    // The contract under test is the deliberate non-compensation:
    // `tokio::time::timeout_at` only stops local waiting; it does NOT
    // prove the IdP request never reached the vendor. Compensating
    // here would let the retry loop re-insert the Provisioning row
    // and re-call `provision_tenant`, potentially orphaning a vendor-
    // side tenant created by the original (post-deadline) request.
    // The saga MUST therefore leave the row in place for the
    // provisioning reaper to classify on its own tick.
    let repo = Arc::new(FakeTenantRepo::new());
    let repo_for_assert = Arc::clone(&repo);
    let (idp, svc) = make_bootstrap(repo, FakeOutcome::Hang);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());
    let idp_for_assert = Arc::clone(&idp);
    let provision_entered = Arc::clone(&idp.provision_entered);

    let saga = tokio::spawn(async move { svc.run().await });

    // Wait until the saga deterministically enters `provision_tenant`
    // (the fake's first action is `provision_entered.notify_one()`,
    // BEFORE awaiting the never-resolving Hang future). This
    // replaces yield-spin with a positive synchronization primitive
    // — a future refactor that adds an intermediate `.await` before
    // `provision_tenant` cannot silently break this test by
    // stretching the yield envelope.
    provision_entered.notified().await;

    // Advance virtual time past the bootstrap deadline. With
    // `idp_wait_timeout = 1` the deadline trips at 1s after
    // run() entry; 5s is a comfortable cushion that also exceeds
    // the per-iteration backoff so any retry loop re-entry would
    // also re-trip the deadline rather than mask the timeout.
    tokio::time::advance(std::time::Duration::from_secs(5)).await;

    let err = saga
        .await
        .expect("saga task must complete")
        .expect_err("provision_tenant timeout MUST surface as IdpUnavailable");

    // Surface contract: IdpUnavailable with a "timed out" detail so
    // operators can correlate the bootstrap failure with the
    // dedicated `am.bootstrap` warn-log emitted on this path.
    match &err {
        DomainError::IdpUnavailable { detail } => assert!(
            detail.contains("timed out"),
            "IdpUnavailable.detail must mention 'timed out', got {detail:?}"
        ),
        other => panic!("expected IdpUnavailable, got {other:?}"),
    }

    // Compensation contract — the load-bearing invariant of the
    // timeout branch. Both checks pin the timeout-as-ambiguous
    // semantics: refactoring this arm to reuse the `CleanFailure`
    // path (which DOES compensate) would silently delete the local
    // row while a vendor-side tenant may exist, orphaning it.
    let row = repo_for_assert
        .find_by_id_unchecked(root_id())
        .expect("Provisioning row MUST remain for the reaper to pick up");
    assert!(
        matches!(row.status, TenantStatus::Provisioning),
        "row must remain in Provisioning status, got {row:?}"
    );
    assert_eq!(
        idp_for_assert.provision_call_count(),
        1,
        "provision_tenant MUST have been attempted exactly once before the deadline tripped"
    );
    assert_eq!(
        idp_for_assert.deprovision_calls.lock().expect("lock").len(),
        0,
        "deprovision_tenant MUST NOT be called on a timeout (vendor-side state is ambiguous)"
    );

    // Telemetry: the `am.bootstrap` warn-log is the single
    // operator-visible signal that the saga left a row behind for
    // the reaper. Pin it so a refactor that drops the log silently
    // removes incident-response context.
    assert!(
        logs_contain("exceeded the bootstrap deadline"),
        "expected 'exceeded the bootstrap deadline' warn-log from the timeout branch"
    );
}

#[tokio::test]
async fn run_returns_active_root_on_clean_noroot_path() {
    // Green-path E2E: classify NoRoot → preflight →
    // insert_root_provisioning → finalize → activate_tenant.
    // Pins the load-bearing invariant
    // "run() returns Ok(Active) on the clean fresh-bootstrap path".
    //
    // All other Ok-returning tests come in via skip-paths
    // (`run_with_active_root_skips_idempotently`,
    // `run_with_in_flight_provisioning_root_skips_when_peer_finalizes`)
    // which short-circuit BEFORE the saga's finalize-and-activate
    // chain. A regression in finalize / activate_tenant / closure
    // materialization would not surface there but would here.
    let repo = Arc::new(FakeTenantRepo::new());
    let repo_for_assert = Arc::clone(&repo);
    let (idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    let root = svc
        .run()
        .await
        .expect("clean NoRoot path MUST return Ok(active_root)");

    // Surface contract: shape of the returned model.
    assert_eq!(root.id, root_id());
    assert!(root.parent_id.is_none(), "root MUST have parent_id = None");
    assert_eq!(root.depth, 0, "root MUST sit at depth 0");
    assert!(
        matches!(root.status, TenantStatus::Active),
        "run() MUST return Active root, got {root:?}"
    );

    // Repo state contract: row in storage is also Active (saga
    // performed the Provisioning → Active flip via activate_tenant).
    let stored = repo_for_assert
        .find_by_id_unchecked(root_id())
        .expect("activated row MUST remain in repo");
    assert!(
        matches!(stored.status, TenantStatus::Active),
        "row in repo MUST be Active, got {stored:?}"
    );

    // Closure materialization contract: activation inserts the
    // (root, root) self-row.
    let closure = repo_for_assert.snapshot_closure();
    assert!(
        closure
            .iter()
            .any(|c| c.ancestor_id == root_id() && c.descendant_id == root_id()),
        "activation MUST insert the root self-closure-row, got {closure:?}"
    );

    // IdP contract: provision_tenant called exactly once on the
    // green path.
    assert_eq!(
        idp.provision_call_count(),
        1,
        "green-path saga MUST call provision_tenant exactly once"
    );
}

#[tokio::test]
async fn run_rejects_oversized_raw_root_name_before_side_effects() {
    let repo = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let mut cfg = bootstrap_cfg();
    // Bootstrap persists the raw config; unlike create/update it must not trim.
    cfg.root_name = format!(" {} ", "x".repeat(254));
    let svc = BootstrapService::new(
        repo.clone(),
        idp.clone(),
        cfg,
        root_type_cfg(),
        Duration::ZERO,
    )
    .with_types_registry(StubTypesRegistry::arc());
    let err = svc
        .run()
        .await
        .expect_err("raw configured name exceeds 255 scalars");
    assert!(matches!(err, DomainError::Validation { detail } if detail.contains("name")));
    assert!(repo.find_by_id_unchecked(root_id()).is_none());
    assert_eq!(idp.provision_call_count(), 0);
}

#[tokio::test]
async fn run_preserves_valid_raw_padded_root_name() {
    let repo = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let mut cfg = bootstrap_cfg();
    let name = format!(" {} ", "\u{44f}".repeat(253));
    cfg.root_name = name.clone();
    let svc = BootstrapService::new(repo.clone(), idp, cfg, root_type_cfg(), Duration::ZERO)
        .with_types_registry(StubTypesRegistry::arc());
    svc.run().await.expect("255 raw scalars");
    assert_eq!(
        repo.find_by_id_unchecked(root_id()).expect("root").name,
        name
    );
}

#[tokio::test]
async fn local_root_config_validation_has_no_optional_registry_bypass() {
    for (name, metadata) in [
        ("x".repeat(256), None),
        (
            "root".to_owned(),
            Some(serde_json::json!("x".repeat(
                crate::domain::tenant::service::MAX_IDP_METADATA_BYTES + 1
            ))),
        ),
    ] {
        let mut cfg = bootstrap_cfg();
        cfg.root_name = name;
        cfg.root_tenant_metadata = metadata;
        let svc = BootstrapService::new(
            Arc::new(FakeTenantRepo::new()),
            Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok)),
            cfg,
            root_type_cfg(),
            Duration::ZERO,
        );
        let err = svc
            .preflight_root_config()
            .expect_err("local checks run without a registry");
        assert!(matches!(err, DomainError::Validation { .. }));
    }
}

// ---------------------------------------------------------------------
// run() ProvisioningRootResume — stuck (>2x timeout) is fail-fast,
// in-flight (<=2x timeout) waits for the deadline.
// ---------------------------------------------------------------------

/// Seed a `Provisioning` root with `created_at = now - age_secs`
/// against the **real** wall clock. The age check inside `run()`
/// uses `OffsetDateTime::now_utc()`, so the row's `created_at` MUST
/// be relative to wall-clock-now (not the pinned `epoch_ts` used by
/// other fixtures) for the stuck-vs-in-flight branch to behave
/// deterministically.
fn seed_root_with_age(repo: &FakeTenantRepo, age_secs: i64) {
    let now = OffsetDateTime::now_utc();
    let created_at = now - time::Duration::seconds(age_secs);
    repo.insert_tenant_raw(TenantModel {
        id: root_id(),
        parent_id: None,
        name: "platform-root".into(),
        status: TenantStatus::Provisioning,
        self_managed: false,
        tenant_type_uuid: root_type_uuid(),
        depth: 0,
        created_at,
        updated_at: now,
        deleted_at: None,
    });
}

#[tokio::test]
async fn bootstrap_compensates_stuck_provisioning_row_synchronously_when_idp_confirms_teardown() {
    // `idp_wait_timeout = 1` (cfg), so `stuck_threshold = 2s`.
    // Age = 10s > 2s → stuck branch fires. With the IdP confirming
    // deprovision (`Ok(())`) and a fresh `provision_tenant` returning
    // `Ok`, the saga compensates the stuck row in-band and restarts
    // through the standard NoRoot path to activate a new root.
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&repo, 10);
    let repo_for_assert = Arc::clone(&repo);
    let (idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    let model = svc
        .run()
        .await
        .expect("in-band compensation MUST recover and activate a fresh root");

    assert_eq!(model.id, root_id());
    assert!(
        matches!(model.status, TenantStatus::Active),
        "expected Active root, got {model:?}"
    );
    assert_eq!(
        idp.deprovision_calls.lock().expect("lock").len(),
        1,
        "stuck-row compensation MUST invoke deprovision_tenant exactly once"
    );
    assert_eq!(
        idp.provision_call_count(),
        1,
        "after in-band reap, the saga MUST issue exactly one fresh provision_tenant call"
    );
    let row = repo_for_assert
        .find_by_id_unchecked(root_id())
        .expect("a fresh root row must exist after recovery");
    assert!(
        matches!(row.status, TenantStatus::Active),
        "recovered row must be Active, got {row:?}"
    );
}

#[tokio::test]
async fn bootstrap_falls_through_to_deferred_to_reaper_when_inband_compensation_fails() {
    // `idp_wait_timeout = 1` (cfg), so `stuck_threshold = 2s`.
    // Age = 10s > 2s → stuck branch fires. Deprovision returns
    // `Retryable`, so in-band compensation cannot confirm cleanup
    // and the saga surfaces the existing `deferred_to_reaper`
    // terminal without dropping the local Provisioning row.
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&repo, 10);
    let repo_for_assert = Arc::clone(&repo);
    let (idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    idp.set_deprovision_outcome(FakeDeprovisionOutcome::Retryable);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    let err = svc
        .run()
        .await
        .expect_err("non-clean in-band compensation MUST surface as Internal (deferred to reaper)");

    match &err {
        DomainError::Internal { diagnostic, .. } => {
            assert!(
                diagnostic.contains("deferred to reaper"),
                "error must mention reaper deferral, got: {diagnostic}"
            );
        }
        other => panic!("expected Internal (deferred-to-reaper), got {other:?}"),
    }
    assert_eq!(
        idp.deprovision_calls.lock().expect("lock").len(),
        1,
        "stuck-row compensation MUST attempt deprovision_tenant exactly once before deferring"
    );
    assert_eq!(
        idp.provision_call_count(),
        0,
        "compensation failure MUST NOT advance to provision_tenant; the row is left for the reaper"
    );
    let row = repo_for_assert
        .find_by_id_unchecked(root_id())
        .expect("stuck row MUST remain in place when in-band compensation fails");
    assert!(
        matches!(row.status, TenantStatus::Provisioning),
        "stuck row must remain in Provisioning when compensation failed, got {row:?}"
    );
    assert!(
        !repo_for_assert.has_claim(root_id()),
        "the claim is released, so that the reaper can take the row"
    );
}

#[tokio::test(start_paused = true)]
async fn run_with_in_flight_provisioning_root_waits_until_deadline() {
    // `idp_wait_timeout = 1` → stuck_threshold = 2s. Age = 0
    // (just inserted) → in-flight branch. Peer never finalizes, so
    // we hit the deadline and surface IdpUnavailable.
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&repo, 0);
    let (idp, svc) = make_bootstrap(repo, FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    let err = svc
        .run()
        .await
        .expect_err("in-flight peer that never finalizes MUST exhaust the deadline");

    assert!(
        matches!(err, DomainError::IdpUnavailable { .. }),
        "expected IdpUnavailable, got {err:?}"
    );
    assert_eq!(
        idp.provision_call_count(),
        0,
        "in-flight branch waits for the peer; this replica MUST NOT contact the IdP"
    );
}

#[tokio::test(start_paused = true)]
async fn run_with_in_flight_provisioning_root_skips_when_peer_finalizes() {
    // Companion to `run_with_in_flight_provisioning_root_waits_until_deadline`:
    // same in-flight starting shape, but the peer's saga flips the row
    // to Active mid-wait. The classify on the next loop iteration must
    // observe `ActiveRootExists` and return the existing row without
    // ever calling the IdP from this replica.
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&repo, 0); // Provisioning, age=0 → in-flight branch
    let repo_for_saga = Arc::clone(&repo);
    let (idp, svc) = make_bootstrap(repo_for_saga, FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());
    let idp_for_assert = Arc::clone(&idp);

    let saga = tokio::spawn(async move { svc.run().await });

    // Yield once so the saga reaches its first per-iteration sleep arm.
    tokio::task::yield_now().await;

    // Peer's saga finalised the root: flip the seeded row to Active.
    // `insert_tenant_raw` inserts/overwrites by id, so this acts as an
    // in-place state mutation visible to the next `classify`.
    let now = OffsetDateTime::now_utc();
    repo.insert_tenant_raw(TenantModel {
        id: root_id(),
        parent_id: None,
        name: "platform-root".into(),
        status: TenantStatus::Active,
        self_managed: false,
        tenant_type_uuid: root_type_uuid(),
        depth: 0,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    });

    // Advance virtual time past the in-flight branch's per-iteration
    // sleep (1s @ `idp_retry_backoff_initial`) so the next
    // `classify` runs and observes the now-Active row.
    //
    // Note: 2s also breaches the 1s `idp_wait_timeout` deadline
    // captured at `run()` entry. This test passes only because the
    // `ActiveRootExists` arm short-circuits with `Ok` BEFORE the
    // deadline check on the `ProvisioningRootResume` arm fires (see
    // `service.rs::run` loop ordering: the match arms are evaluated
    // in declaration order, ActiveRootExists first). A future
    // refactor that reorders arms or moves the deadline check above
    // ActiveRootExists would silently flip this assertion from
    // `Ok(Active)` to `Err(IdpUnavailable)` — re-tune the sleep
    // (e.g. 800ms via `tokio::time::advance`) if that ordering
    // contract is ever loosened.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    let model = saga
        .await
        .expect("saga task must complete")
        .expect("peer-finalised in-flight branch MUST surface as Ok(Active)");

    assert_eq!(model.id, root_id());
    assert!(
        matches!(model.status, TenantStatus::Active),
        "peer's finalisation must be observed as Active, got {model:?}"
    );
    assert_eq!(
        idp_for_assert.provision_call_count(),
        0,
        "peer-finalised branch must NOT contact the IdP from this replica"
    );
}

#[tokio::test(start_paused = true)]
async fn run_takes_over_when_peer_compensates_mid_resume_wait() {
    // ProvisioningRootResume → NoRoot transition: the row we saw in
    // Provisioning at initial classify is gone by the time we
    // re-classify in the loop (peer's saga compensated, or the
    // reaper picked it up). The `pending_takeover_precheck` flag
    // forces the takeover bridge — preflight — before we proceed
    // to insert. After the bridge runs, the saga drives the green
    // path (Insert → Finalize → activate) to completion.
    //
    // Pins three load-bearing invariants of the Resume → takeover
    // arc that no other test exercises end-to-end:
    //   1. The transition exists: NoRoot in the loop after a Resume
    //      observation routes to TakeoverPreflight, not directly
    //      to Insert.
    //   2. provision_tenant is called exactly once — the wait path
    //      itself does NOT contact the IdP from this replica.
    //   3. The end state is Ok(Active); the takeover bridge does
    //      not regress to a deadline-trip terminal arm.
    //
    // Uses `bootstrap_cfg_long_deadline` (30s budget) so the
    // takeover bridge has room to complete after waking from the
    // 1s Sleep(PeerInProgress) — the standard 1s-deadline cfg
    // would trip the deadline check on wake-up.
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&repo, 0); // Provisioning, age=0 → Resume in-flight
    let repo_for_saga = Arc::clone(&repo);
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let svc = BootstrapService::new(
        repo_for_saga,
        idp.clone() as Arc<dyn IdpPluginClient>,
        bootstrap_cfg_long_deadline(),
        root_type_cfg(),
        Duration::ZERO,
    )
    .with_types_registry(StubTypesRegistry::arc());
    let idp_for_assert = Arc::clone(&idp);

    let saga = tokio::spawn(async move { svc.run().await });

    // Yield once so the saga reaches its first per-iteration sleep
    // arm: initial classify saw Resume → set takeover flag → loop
    // classify saw Resume again → emit retry metric →
    // Sleep(PeerInProgress).
    tokio::task::yield_now().await;

    // Peer compensated mid-wait: delete the Provisioning row
    // through the production-shaped trait method. Passing
    // `expected_claimed_by = None` matches the saga-side
    // compensation contract (no reaper claim held). The next loop
    // classify will observe NoRoot, take the takeover branch, and
    // proceed.
    repo.compensate_provisioning(&AccessScope::allow_all(), root_id(), None)
        .await
        .expect("peer compensation MUST succeed in test");

    // Advance virtual time past the 1s per-iteration backoff so
    // the saga wakes from Sleep(PeerInProgress) and re-classifies.
    // After takeover the chain runs synchronously
    // (TakeoverPreflight → Insert → Finalize → Terminal),
    // so 1500ms is enough to wake the sleep AND stay well under
    // the 30s `bootstrap_cfg_long_deadline()` budget. `advance` is
    // preferred over `sleep` here because it makes the intent
    // ("push virtual time") explicit instead of relying on
    // sleep's auto-advance side effect.
    tokio::time::advance(std::time::Duration::from_millis(1500)).await;

    let model = saga
        .await
        .expect("saga task must complete")
        .expect("takeover-from-Resume MUST surface as Ok(Active)");

    assert_eq!(model.id, root_id());
    assert!(model.parent_id.is_none(), "root MUST have parent_id = None");
    assert!(
        matches!(model.status, TenantStatus::Active),
        "takeover saga MUST return Active root, got {model:?}"
    );
    assert_eq!(
        idp_for_assert.provision_call_count(),
        1,
        "takeover saga MUST call provision_tenant exactly once \
         (the wait path does NOT contact the IdP from this replica)"
    );
}

/// Like [`bootstrap_cfg`] but with a long deadline + 1s backoff cap so
/// the AlreadyExists-streak path can run its three iterations before
/// the deadline trips. With the 1s cap, each retry sleeps 1s; three
/// retries fit comfortably inside the 30s timeout.
fn bootstrap_cfg_long_deadline() -> BootstrapConfig {
    BootstrapConfig {
        root_id: root_id(),
        root_name: "platform-root".into(),
        root_tenant_type: Some(gts::GtsTypeId::new(ROOT_TENANT_TYPE)),
        root_tenant_type_idp_provisioning: Some(false),
        root_tenant_metadata: None,
        idp_wait_timeout: std::time::Duration::from_secs(30),
        idp_retry_backoff_initial: std::time::Duration::from_secs(1),
        idp_retry_backoff_max: std::time::Duration::from_secs(1),
        strict: false,
    }
}

#[tokio::test(start_paused = true)]
async fn insert_retry_exhaustion_surfaces_service_unavailable() {
    let repo = Arc::new(FakeTenantRepo::new());
    let now = OffsetDateTime::now_utc();
    repo.insert_tenant_raw(TenantModel {
        id: Uuid::from_u128(0xDEAD),
        parent_id: None,
        name: "concurrent-root".into(),
        status: TenantStatus::Active,
        self_managed: false,
        tenant_type_uuid: root_type_uuid(),
        depth: 0,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    });
    repo.hide_platform_root_reads();

    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let svc = BootstrapService::new(
        Arc::clone(&repo),
        idp.clone() as Arc<dyn IdpPluginClient>,
        bootstrap_cfg_long_deadline(),
        root_type_cfg(),
        Duration::ZERO,
    )
    .with_types_registry(StubTypesRegistry::arc());

    let err = svc
        .run()
        .await
        .expect_err("an unobservable concurrent root must exhaust insert retries");
    assert!(
        matches!(
            err,
            DomainError::ServiceUnavailable { ref detail, .. }
                if detail.contains("repository view did not expose")
        ),
        "an unobserved concurrent winner must not be reported as binding drift: {err:?}"
    );
    assert_eq!(
        idp.provision_call_count(),
        0,
        "insert conflicts must exhaust before contacting the IdP"
    );
}

#[tokio::test]
async fn run_rejects_existing_root_id_drift_before_insert() {
    let repo = Arc::new(FakeTenantRepo::new());
    let now = OffsetDateTime::now_utc();
    let drifted_id = Uuid::from_u128(0xDEAD);
    repo.insert_tenant_raw(TenantModel {
        id: drifted_id,
        parent_id: None,
        name: "drifted-root".into(),
        status: TenantStatus::Active,
        self_managed: false,
        tenant_type_uuid: root_type_uuid(),
        depth: 0,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    });

    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let svc = BootstrapService::new(
        Arc::clone(&repo),
        idp.clone() as Arc<dyn IdpPluginClient>,
        bootstrap_cfg_long_deadline(),
        root_type_cfg(),
        Duration::ZERO,
    );
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    let err = svc
        .run()
        .await
        .expect_err("drifted root_id must abort during classification");

    match &err {
        DomainError::RootBindingMismatch { detail } => {
            assert!(
                detail.contains("configured root_id"),
                "binding mismatch must explain the drift, got: {detail}"
            );
        }
        other => panic!("expected RootBindingMismatch, got {other:?}"),
    }
    assert_eq!(
        idp.provision_call_count(),
        0,
        "drifted root id must be rejected before contacting the IdP"
    );
}

#[tokio::test(start_paused = true)]
async fn step3_failure_under_idp_required_keeps_provisioning_row_on_unsupported_deprovision() {
    // Pin the orphan-prevention contract from cypilot/CodeRabbit
    // round 4: when `idp.required = true` and step-3 (`activate_tenant`)
    // fails AFTER `provision_tenant` succeeded, `compensate_step3_failure`
    // calls `deprovision_tenant`. If the IdP plugin returns
    // `UnsupportedOperation`, the local Provisioning row MUST NOT be
    // deleted — vendor-side state may exist that AM cannot reach,
    // so the row has to stay for the reaper to take ownership.
    //
    // The symmetric `TenantService` invariant is pinned by
    // `hard_delete_batch_defers_unsupported_when_idp_required_true` and
    // `reaper_marks_unsupported_terminal_when_idp_required_true`.
    let repo = Arc::new(FakeTenantRepo::new());
    repo.expect_next_activation_failure("synthetic finalisation tx abort");

    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    idp.set_deprovision_outcome(FakeDeprovisionOutcome::Unsupported);

    let svc = BootstrapService::new(
        Arc::clone(&repo),
        idp.clone() as Arc<dyn IdpPluginClient>,
        bootstrap_cfg(),
        root_type_cfg(),
        Duration::ZERO,
    );
    let svc = svc
        .with_types_registry(StubTypesRegistry::arc())
        .with_idp_required(true);

    let err = svc
        .run()
        .await
        .expect_err("step-3 finalisation failure must propagate");
    assert!(
        matches!(err, DomainError::Internal { .. }),
        "expected Internal (synthetic activate_tenant abort), got {err:?}"
    );

    // Step-3 ran exactly once before failing.
    assert_eq!(
        idp.provision_call_count(),
        1,
        "saga must reach provision_tenant before activate_tenant fails"
    );
    // Compensator MUST have called deprovision_tenant once.
    assert_eq!(
        idp.deprovision_calls.lock().expect("lock").len(),
        1,
        "compensate_step3_failure must attempt vendor-side deprovision"
    );
    // Critical invariant: the Provisioning row is still in the repo.
    // `idp.required=true` + `UnsupportedOperation` deprovision means
    // the vendor side may still own state — deleting locally would
    // orphan it.
    let surviving = repo.find_by_id_unchecked(root_id()).expect(
        "Provisioning row must remain for the reaper after unsupported_required step-3 failure",
    );
    assert!(
        matches!(surviving.status, TenantStatus::Provisioning),
        "row must still be in Provisioning, got status={:?}",
        surviving.status,
    );
    assert!(
        !repo.has_claim(root_id()),
        "the claim is released, so that the reaper can take the row"
    );
}

// ---------------------------------------------------------------------
// Compensation: the root is claimed before its IdP part is removed.
// ---------------------------------------------------------------------

/// The status of the root in the repository.
fn root_status(repo: &FakeTenantRepo) -> Option<TenantStatus> {
    repo.find_by_id_unchecked(root_id()).map(|row| row.status)
}

fn deprovision_count(idp: &FakeIdpProvisioner) -> usize {
    idp.deprovision_calls.lock().expect("lock").len()
}

/// The COMMIT of the activation reached the database and only its answer was
/// lost. The bootstrap ends as it does when a peer has activated the root.
#[tokio::test]
#[tracing_test::traced_test]
async fn run_returns_the_root_when_the_answer_of_its_activation_is_lost() {
    let repo = Arc::new(FakeTenantRepo::new());
    repo.lose_next_activation_answer("connection closed");
    let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());
    counted::start();

    let root = svc.run().await.expect("the root is active");

    assert_eq!(root.id, root_id());
    assert_eq!(root.status, TenantStatus::Active);
    assert_eq!(root_status(&repo), Some(TenantStatus::Active));
    assert_eq!(deprovision_count(&idp), 0, "the IdP part of the root stays");
    assert_eq!(idp.provision_call_count(), 1);
    assert!(logs_contain("answer was lost"));
    assert_eq!(
        counted::samples(AM_BOOTSTRAP_LIFECYCLE, "phase=step3_compensation"),
        ["phase=step3_compensation classification=already_active outcome=reclassify"]
    );
}

/// The reaper has removed the root before the provisioning was finished, so
/// nothing in AM points to the part that the `IdP` has now. This run removes it.
#[tokio::test]
#[tracing_test::traced_test]
async fn run_removes_the_late_idp_part_of_a_root_that_is_gone() {
    let repo = Arc::new(FakeTenantRepo::new());
    repo.expect_next_activation_failure("the activation aborted");
    repo.expect_next_claim(NextClaimOutcome::PeerRemovesFirst);
    let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());
    counted::start();

    let result = svc.run().await;

    assert!(
        matches!(&result, Err(DomainError::Internal { diagnostic, .. })
            if diagnostic.contains("the activation aborted")),
        "bootstrap ends with the error of the activation, got {result:?}"
    );
    assert_eq!(deprovision_count(&idp), 1);
    assert_eq!(root_status(&repo), None);
    assert!(!repo.has_claim(root_id()));
    let counts = counted::samples(AM_BOOTSTRAP_LIFECYCLE, "phase=step3_compensation");
    assert!(counts.is_empty(), "{counts:?}");
    assert!(!logs_contain("may remain"));
}

/// The root is gone, and another root has its place. The row cannot be put
/// back, so the `IdP` is not called and an operator has to learn of the part.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn run_warns_of_a_late_idp_part_that_it_cannot_remove() {
    let repo = Arc::new(FakeTenantRepo::new());
    repo.expect_next_activation_failure("the activation aborted");
    repo.expect_next_claim(NextClaimOutcome::AnotherRootFirst);
    let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());
    counted::start();

    let result = svc.run().await;

    assert!(
        matches!(&result, Err(DomainError::Internal { diagnostic, .. })
            if diagnostic.contains("the activation aborted")),
        "bootstrap ends with the error of the activation, got {result:?}"
    );
    assert_eq!(deprovision_count(&idp), 0);
    assert_eq!(
        counted::samples(AM_BOOTSTRAP_LIFECYCLE, "phase=step3_compensation"),
        ["phase=step3_compensation classification=idp_unconfirmed outcome=failure"]
    );
    let root = root_id().to_string();
    logs_assert(|lines| {
        let told = |line: &&&str| line.contains("may remain") && line.contains(&root);
        match lines.iter().filter(told).count() {
            1 => Ok(()),
            n => Err(format!("one warning about the IdP part, got {n}")),
        }
    });
}

/// Run the bootstrap with an `IdP` that does not say how the provisioning of
/// the root ended, or gives no answer before the deadline. The next claim of the
/// root ends with `claim`.
async fn run_with_unknown_outcome(
    outcome: FakeOutcome,
    claim: NextClaimOutcome,
) -> (Arc<FakeTenantRepo>, DomainError) {
    let repo = Arc::new(FakeTenantRepo::new());
    repo.expect_next_claim(claim);
    let (idp, svc) = make_bootstrap(Arc::clone(&repo), outcome);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());
    counted::start();

    let result = tokio::time::timeout(PATIENCE * 3, svc.run()).await;

    let error = result
        .expect("the bootstrap ends")
        .expect_err("nobody knows whether the IdP has the root");
    assert_eq!(idp.provision_call_count(), 1);
    assert_eq!(deprovision_count(&idp), 0, "the IdP is for the reaper");
    (repo, error)
}

/// The reaper of another replica has removed the root while the provisioning
/// still ran, or it will be there soon. The row is there for the reaper. The
/// `IdP` can still be at work, so the reaper does not ask it at once.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn run_keeps_the_root_when_nobody_knows_how_its_provisioning_ended() {
    let removed = || NextClaimOutcome::PeerRemovesFirst;
    for (outcome, claim) in [
        (FakeOutcome::Ambiguous, removed()),
        (FakeOutcome::Hang, removed()),
        (FakeOutcome::Hang, NextClaimOutcome::Ok),
    ] {
        let timed_out = matches!(outcome, FakeOutcome::Hang);

        let (repo, error) = run_with_unknown_outcome(outcome, claim).await;

        let idp_unavailable = matches!(error, DomainError::IdpUnavailable { .. });
        assert_eq!(idp_unavailable, timed_out, "got {error:?}");
        assert_eq!(root_status(&repo), Some(TenantStatus::Provisioning));
        assert!(repo.has_claim(root_id()));
        let counts = counted::samples(AM_BOOTSTRAP_LIFECYCLE, "phase=ambiguous_provisioning");
        assert!(counts.is_empty(), "{counts:?}");
    }
    assert!(!logs_contain("may remain"));
}

/// The root is much younger than the provisioning timeout, so no reaper can have
/// been there. The bootstrap does not touch it, and ends at its deadline.
#[tokio::test(start_paused = true)]
async fn run_leaves_a_young_root_of_an_unknown_outcome_as_it_is() {
    let repo = Arc::new(FakeTenantRepo::new());
    repo.expect_next_claim(NextClaimOutcome::Hang);
    // The rows of the fake are from 2023.
    let century = Duration::from_hours(100 * 365 * 24);
    let svc = BootstrapService::new(
        Arc::clone(&repo),
        Arc::new(FakeIdpProvisioner::new(FakeOutcome::Hang)),
        bootstrap_cfg(),
        root_type_cfg(),
        century,
    )
    .with_types_registry(StubTypesRegistry::arc());

    let start = Instant::now();
    svc.run().await.expect_err("the IdP does not answer");

    let waited = start.elapsed();
    assert!(waited < PATIENCE, "waited {waited:?}");
    assert_eq!(root_status(&repo), Some(TenantStatus::Provisioning));
    assert!(!repo.has_claim(root_id()), "the reaper finds the row");
}

/// The root cannot be kept for the reaper: another root has its place, or the
/// database does not answer.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn run_warns_when_the_root_of_an_unknown_outcome_cannot_be_kept() {
    for (claim, counted_as) in [
        (
            NextClaimOutcome::AnotherRootFirst,
            "classification=idp_unconfirmed outcome=failure",
        ),
        (
            NextClaimOutcome::Hang,
            "classification=not_claimed outcome=deferred_to_reaper",
        ),
    ] {
        run_with_unknown_outcome(FakeOutcome::Ambiguous, claim).await;

        let phase = "phase=ambiguous_provisioning";
        assert_eq!(
            counted::samples(AM_BOOTSTRAP_LIFECYCLE, phase),
            [format!("{phase} {counted_as}")]
        );
    }
    let root = root_id().to_string();
    logs_assert(|lines| {
        let told = |line: &&&str| line.contains("may remain") && line.contains(&root);
        match lines.iter().filter(told).count() {
            2 => Ok(()),
            n => Err(format!("a warning for each run, got {n}")),
        }
    });
}

/// Without an answer to the claim nobody knows whether the root is active. The
/// second claim does not end before the bootstrap deadline.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn run_leaves_the_idp_part_when_the_claim_of_the_root_fails() {
    let failed = NextClaimOutcome::InternalErr("no connection".to_owned());
    for claim in [failed, NextClaimOutcome::Hang] {
        let repo = Arc::new(FakeTenantRepo::new());
        repo.expect_next_activation_failure("the activation aborted");
        repo.expect_next_claim(claim);
        let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);
        let svc = svc.with_types_registry(StubTypesRegistry::arc());

        let result = svc.run().await;

        assert!(
            matches!(&result, Err(DomainError::Internal { diagnostic, .. })
                if diagnostic.contains("the activation aborted")),
            "bootstrap ends with the error of the activation, got {result:?}"
        );
        assert_eq!(deprovision_count(&idp), 0);
        assert_eq!(root_status(&repo), Some(TenantStatus::Provisioning));
    }
    logs_assert(|lines| {
        let not_claimed = |line: &&&str| line.contains("the root may be active");
        let warnings: Vec<_> = lines.iter().filter(not_claimed).collect();
        match warnings[..] {
            [_, late] if late.contains("has not answered the claim") => Ok(()),
            _ => Err(format!("one warning for each claim, got {warnings:?}")),
        }
    });
}

#[tokio::test(start_paused = true)]
async fn run_leaves_a_root_that_the_reaper_holds() {
    let repo = Arc::new(FakeTenantRepo::new());
    let reaper = Uuid::from_u128(0xBEEF);
    repo.seed_claim(root_id(), reaper);
    let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    let result = svc.run().await;

    assert!(
        matches!(result, Err(DomainError::Conflict { .. })),
        "bootstrap ends with the error of the activation, got {result:?}"
    );
    assert_eq!(deprovision_count(&idp), 0);
    assert_eq!(root_status(&repo), Some(TenantStatus::Provisioning));
    assert_eq!(repo.find_claim_unchecked(root_id()), Some(reaper));
}

#[tokio::test]
async fn run_releases_the_claim_when_the_row_delete_fails() {
    let repo = Arc::new(FakeTenantRepo::new());
    repo.expect_next_activation_failure("the activation aborted");
    repo.expect_next_compensation_failure("no connection");
    let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    svc.run().await.expect_err("the activation failed");

    assert_eq!(deprovision_count(&idp), 1);
    assert_eq!(root_status(&repo), Some(TenantStatus::Provisioning));
    assert!(!repo.has_claim(root_id()), "the reaper finds the row");
}

/// The database can stop answering after the claim. The gear starts or fails
/// all the same, and the reaper takes the claim over when it is old.
#[tokio::test(start_paused = true)]
async fn run_does_not_wait_without_end_for_the_release_of_the_claim() {
    let stuck = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&stuck, 10);
    let not_activated = Arc::new(FakeTenantRepo::new());
    not_activated.expect_next_activation_failure("the activation aborted");
    for repo in [stuck, not_activated] {
        repo.hang_next_claim_release();
        let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);
        idp.set_deprovision_outcome(FakeDeprovisionOutcome::Retryable);
        let svc = svc.with_types_registry(StubTypesRegistry::arc());

        let result = tokio::time::timeout(PATIENCE * 2, svc.run()).await;

        let result = result.expect("the bootstrap ends");
        assert!(result.is_err(), "got {result:?}");
        assert_eq!(deprovision_count(&idp), 1);
        assert_eq!(root_status(&repo), Some(TenantStatus::Provisioning));
    }
}

/// A peer replica that was thought dead activates the root at the moment when
/// this one starts to remove it.
#[tokio::test]
async fn stuck_root_that_a_peer_activates_meanwhile_is_kept() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&repo, 10);
    repo.expect_next_claim(NextClaimOutcome::PeerActivatesFirst);
    let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);

    let root = svc.run().await.expect("the root of the peer");

    assert_eq!(root.status, TenantStatus::Active);
    assert_eq!(deprovision_count(&idp), 0, "the IdP part of the root stays");
    assert_eq!(idp.provision_call_count(), 0);
    assert_eq!(root_status(&repo), Some(TenantStatus::Active));
}

/// Another worker has removed the stuck root. The checks that come before an
/// insert run, as for any root that vanishes while this replica waits.
#[tokio::test]
async fn stuck_root_that_a_peer_removes_meanwhile_is_created_again() {
    let removed_by_a_peer = || {
        let repo = Arc::new(FakeTenantRepo::new());
        seed_root_with_age(&repo, 10);
        repo.expect_next_claim(NextClaimOutcome::PeerRemovesFirst);
        make_bootstrap(repo, FakeOutcome::Ok)
    };

    let (idp, svc) = removed_by_a_peer();
    let svc = svc.with_types_registry(StubTypesRegistry::arc());
    let root = svc.run().await.expect("a fresh root");
    assert_eq!(root.status, TenantStatus::Active);
    assert_eq!(deprovision_count(&idp), 0);
    assert_eq!(idp.provision_call_count(), 1);

    // Without a registry the root type cannot be checked.
    let (idp, svc) = removed_by_a_peer();
    let refused = svc.run().await;
    assert!(
        matches!(refused, Err(DomainError::ServiceUnavailable { .. })),
        "got {refused:?}"
    );
    assert_eq!(idp.provision_call_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn stuck_root_without_a_claim_is_left_to_the_reaper() {
    let reaper = Uuid::from_u128(0xBEEF);
    let failed = NextClaimOutcome::InternalErr("no connection".to_owned());
    for (claim, holder) in [
        (failed, None),
        (NextClaimOutcome::Hang, None),
        (NextClaimOutcome::Ok, Some(reaper)),
    ] {
        let repo = Arc::new(FakeTenantRepo::new());
        seed_root_with_age(&repo, 10);
        repo.expect_next_claim(claim);
        if let Some(worker) = holder {
            repo.seed_claim(root_id(), worker);
        }
        let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);

        let result = svc.run().await;

        assert!(
            matches!(&result, Err(DomainError::Internal { diagnostic, .. })
                if diagnostic.contains("deferred to reaper")),
            "got {result:?}"
        );
        assert_eq!(deprovision_count(&idp), 0);
        assert_eq!(root_status(&repo), Some(TenantStatus::Provisioning));
        assert_eq!(repo.find_claim_unchecked(root_id()), holder);
    }
}

/// A process has stopped while it held the claim of the stuck root. When the
/// bootstrap is `strict` no reaper runs before it has succeeded, so it has to
/// take the old claim over itself.
#[tokio::test]
async fn stuck_root_with_an_old_claim_is_removed_and_created_again() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&repo, 10);
    repo.seed_claim(root_id(), Uuid::from_u128(0xBEEF));
    repo.age_claim(root_id());
    let (idp, svc) = make_bootstrap(Arc::clone(&repo), FakeOutcome::Ok);
    let svc = svc.with_types_registry(StubTypesRegistry::arc());

    let root = svc.run().await.expect("a fresh root");

    assert_eq!(root.status, TenantStatus::Active);
    assert_eq!(deprovision_count(&idp), 1);
    assert_eq!(idp.provision_call_count(), 1);
}

/// The bootstrap deadline can be longer than a claim lasts. The `IdP` call that
/// removes the root ends before another worker can take the claim over.
#[tokio::test(start_paused = true)]
async fn removal_of_a_root_ends_before_its_claim_is_old() {
    let stuck = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&stuck, 3 * 60 * 60);
    let not_activated = Arc::new(FakeTenantRepo::new());
    not_activated.expect_next_activation_failure("the activation aborted");
    for repo in [stuck, not_activated] {
        let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
        idp.set_deprovision_outcome(FakeDeprovisionOutcome::Hang);
        let cfg = BootstrapConfig {
            idp_wait_timeout: Duration::from_hours(1),
            ..bootstrap_cfg()
        };
        let svc = BootstrapService::new(
            Arc::clone(&repo),
            idp.clone() as Arc<dyn IdpPluginClient>,
            cfg,
            root_type_cfg(),
            Duration::ZERO,
        )
        .with_types_registry(StubTypesRegistry::arc());

        let start = Instant::now();
        let result = svc.run().await;

        let waited = start.elapsed();
        assert!(waited < Duration::from_mins(10), "waited {waited:?}");
        assert!(result.is_err(), "got {result:?}");
        assert_eq!(deprovision_count(&idp), 1);
        assert_eq!(root_status(&repo), Some(TenantStatus::Provisioning));
        assert!(repo.has_claim(root_id()), "the IdP can still be at work");
    }
}

/// The bootstrap deadline can be longer than a claim lasts. A claim that has
/// waited that long would be old when the `IdP` is called.
#[tokio::test(start_paused = true)]
async fn claim_of_a_stuck_root_does_not_wait_for_the_bootstrap_deadline() {
    let repo = Arc::new(FakeTenantRepo::new());
    seed_root_with_age(&repo, 100);
    repo.expect_next_claim(NextClaimOutcome::Hang);
    let idp = Arc::new(FakeIdpProvisioner::new(FakeOutcome::Ok));
    let svc = BootstrapService::new(
        Arc::clone(&repo),
        idp.clone() as Arc<dyn IdpPluginClient>,
        bootstrap_cfg_long_deadline(),
        root_type_cfg(),
        Duration::ZERO,
    );

    let start = Instant::now();
    let result = svc.run().await;

    let waited = start.elapsed();
    assert!(waited < PATIENCE * 2, "waited {waited:?} for the claim");
    assert!(result.is_err(), "got {result:?}");
    assert_eq!(deprovision_count(&idp), 0);
}

// ---------------------------------------------------------------------
// preflight over the platform registry
// ---------------------------------------------------------------------

const PLATFORM_ROOT_TYPE: &str = gts_id!("cf.core.am.tenant_type.v1~cf.core.am.platform.v1~");

async fn run_preflight_against(
    registry: Arc<dyn PlatformTypesRegistryApi>,
) -> (Arc<FakeIdpProvisioner>, Result<TenantModel, DomainError>) {
    let (idp, svc) = make_bootstrap(Arc::new(FakeTenantRepo::new()), FakeOutcome::Ok);
    let result = svc.with_types_registry(registry).run().await;
    (idp, result)
}

#[tokio::test(start_paused = true)]
async fn preflight_refuses_an_unregistered_root_type() {
    let registry = Arc::new(types_registry_sdk::testing_platform::MockTypesRegistry::new());

    let (idp, result) = run_preflight_against(registry).await;

    let err = result.expect_err("no root type");
    assert!(
        matches!(err, DomainError::InvalidTenantType { .. }),
        "got {err:?}"
    );
    assert_eq!(idp.provision_call_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn preflight_refuses_a_deleted_root_type() {
    let registry = crate::infra::types_registry::test_helpers::bootstrap_registry();
    let content = registry.content(PLATFORM_ROOT_TYPE).expect("seeded");
    registry.seed_entity(
        types_registry_sdk::testing_platform::Seed::new(PLATFORM_ROOT_TYPE, content).deleted(),
    );

    let (idp, result) = run_preflight_against(registry).await;

    let err = result.expect_err("a tombstoned root type");
    assert!(
        matches!(err, DomainError::InvalidTenantType { .. }),
        "got {err:?}"
    );
    assert_eq!(idp.provision_call_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn preflight_refuses_a_root_type_that_admits_parents() {
    let registry = crate::infra::types_registry::test_helpers::bootstrap_registry();
    let mut content = registry.content(PLATFORM_ROOT_TYPE).expect("seeded");
    content["x-gts-traits"]["allowed_parent_types"] = serde_json::json!([PLATFORM_ROOT_TYPE]);
    registry.seed(PLATFORM_ROOT_TYPE, content);

    let (idp, result) = run_preflight_against(registry).await;

    let err = result.expect_err("a root type cannot have parents");
    assert!(
        matches!(err, DomainError::TypeNotAllowed { .. }),
        "got {err:?}"
    );
    assert_eq!(idp.provision_call_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn preflight_treats_a_snapshot_without_effective_traits_as_internal() {
    let registry = crate::infra::types_registry::test_helpers::Tampered::without_documents(
        crate::infra::types_registry::test_helpers::bootstrap_registry(),
    );

    let (idp, result) = run_preflight_against(Arc::new(registry)).await;

    let err = result.expect_err("an incomplete projection is not an empty list");
    assert!(matches!(err, DomainError::Internal { .. }), "got {err:?}");
    assert_eq!(idp.provision_call_count(), 0);
}

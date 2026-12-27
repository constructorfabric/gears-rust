//! The `am.events` lines of changes that go on without their caller, against a
//! real Postgres.
//!
//! The caller goes away while its transaction waits for the row of the tenant.
//! The change is made all the same, so somebody has to write who asked for it,
//! and only once.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test audit_lines_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management::domain::conversion::model::{
    ConversionSide, NewConversionRequest, TargetMode,
};
use account_management::domain::conversion::repo::ConversionRepo;
use account_management::domain::error::DomainError;
use account_management::domain::principal_lifecycle::PrincipalLifecycleNotifier;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::user::pending_deprovision::DeletionPhase::{Completed, Confirmed};
use account_management::domain::user::pending_deprovision::SETTLE_AFTER;
use account_management::infra::storage::repo_impl::ConversionRepoImpl;
use account_management_sdk::{PrincipalLifecycleEvent, PrincipalLifecycleHookError};
use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use toolkit_security::SecurityContext;
use tracing::Instrument;
use uuid::Uuid;

use common::driver_log::Collected;
use common::membership::{ADMIN, Members};
use common::pg::{PgHarness, bring_up_postgres};
use common::{allow_all, build_services, ctx_for_with_subject};

const REQUEST: &str = "req-42";

async fn members() -> (Members, PgHarness) {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    (Members::new(postgres.harness()).await, postgres)
}

/// Nobody can change a tenant until the returned transaction ends.
async fn block_the_writers(ddl: &DatabaseConnection) -> DatabaseTransaction {
    let lock = ddl.begin().await.expect("begin");
    let sql = "LOCK TABLE user_group_write_state IN ACCESS EXCLUSIVE MODE";
    lock.execute_unprepared(sql).await.expect("lock");
    lock
}

/// Start `request` like the gateway, and drop it when its transaction waits.
async fn hang_up_while_it_waits(
    postgres: &PgHarness,
    request: impl Future<Output = ()> + Send + 'static,
) {
    let span = tracing::info_span!("http_request", request_id = REQUEST);
    let request = toolkit::api::with_request_id(Some(REQUEST.to_owned()), request);
    let caller = tokio::spawn(request.instrument(span));
    postgres.until_waiting(1).await;
    caller.abort();
    let dropped = caller.await.expect_err("it still waits");
    assert!(dropped.is_cancelled(), "{dropped:?}");
}

/// The only line about the event, with the caller and its request.
#[track_caller]
fn assert_one_line(collected: &Collected, event: &str, caller: Uuid) {
    let log = collected.log();
    let [line] = log.events(event)[..] else {
        panic!("one line about `{event}`, got {:?}", log.events(event));
    };
    for part in [caller.to_string(), format!("request_id=\"{REQUEST}\"")] {
        assert!(line.contains(&part), "no `{part}` in: {line}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_soft_deletion_without_its_caller_is_audited_once() {
    let (m, postgres) = members().await;
    let tenant = m.child;
    let now = OffsetDateTime::now_utc();
    let request = NewConversionRequest {
        id: Uuid::new_v4(),
        tenant_id: tenant,
        parent_id: Some(m.tenant),
        child_tenant_name: "child".to_owned(),
        initiator_side: ConversionSide::Parent,
        target_mode: TargetMode::SelfManaged,
        requested_by: Uuid::nil(),
        requested_comment: None,
        expires_at: now + Duration::from_hours(1),
        requested_at: now,
    };
    let conversions = ConversionRepoImpl::new(Arc::clone(&m.harness.provider));
    let pending = conversions.insert_pending(&allow_all(), &request).await;
    pending.expect("a pending conversion");
    let service = build_services(&m.harness).tenant_service;
    let delete = || {
        let service = Arc::clone(&service);
        let ctx = ctx_for_with_subject(m.tenant, ADMIN);
        async move { service.delete_tenant(&ctx, tenant).await.map(drop) }
    };
    let collected = Collected::new();
    let group = m.group_in(tenant).await;
    let refused = collected.of(delete()).await;
    assert!(
        matches!(refused, Err(DomainError::TenantHasResources { .. })),
        "{refused:?}"
    );
    let forget = format!("DELETE FROM user_groups WHERE id = '{group}'");
    let forgotten = postgres.ddl_conn.execute_unprepared(&forget).await;
    forgotten.expect("the group is gone");

    let lock = block_the_writers(&postgres.ddl_conn).await;
    let request = delete();
    let request = async move { request.await.expect("nobody hears this") };
    collected
        .of(hang_up_while_it_waits(&postgres, request))
        .await;
    assert!(
        collected.log().events("soft_delete_requested").is_empty(),
        "nothing is deleted yet"
    );
    lock.rollback().await.expect("unlock");

    collected.until_event("soft_delete_requested").await;
    collected
        .of(delete())
        .await
        .expect("there is nothing to do");
    assert_one_line(&collected, "soft_delete_requested", ADMIN);
    assert_one_line(
        &collected,
        "conversion_auto_cancelled_on_tenant_delete",
        ADMIN,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hard_deletion_without_its_tick_is_audited_once() {
    const EVENT: &str = "hardDeleteCleanupCompleted";
    let (m, postgres) = members().await;
    let (tenant, now) = (m.child, OffsetDateTime::now_utc() - Duration::from_mins(1));
    let (scope, at_once) = (allow_all(), Some(Duration::ZERO));
    let repo = &m.harness.repo;
    let deleted =
        repo.schedule_deletion(&scope, tenant, Uuid::nil(), now, at_once, Box::new(|_| {}));
    deleted.await.expect("soft deletion");
    let service = build_services(&m.harness).tenant_service;
    let collected = Collected::new();
    let lock = block_the_writers(&postgres.ddl_conn).await;

    let tick = {
        let service = Arc::clone(&service);
        async move {
            service.hard_delete_batch(10).await;
        }
    };
    collected.of(hang_up_while_it_waits(&postgres, tick)).await;
    lock.rollback().await.expect("unlock");

    collected.until_event(EVENT).await;
    let left = m.harness.repo.find_by_id(&allow_all(), tenant).await;
    assert!(left.expect("read").is_none(), "the tenant is gone");
    collected.of(service.hard_delete_batch(10)).await;
    let log = collected.log();
    let [line] = log.events(EVENT)[..] else {
        panic!("one line, got {:?}", log.events(EVENT));
    };
    assert!(line.contains(&tenant.to_string()), "{line}");
}

/// The hook of another gear is the last step before the deletion is over. Here
/// it blocks the row that the last write needs.
struct Blocks {
    ddl: DatabaseConnection,
    lock: Mutex<Option<DatabaseTransaction>>,
}

#[async_trait]
impl PrincipalLifecycleNotifier for Blocks {
    async fn notify(
        &self,
        _ctx: &SecurityContext,
        _event: &PrincipalLifecycleEvent,
    ) -> Result<(), PrincipalLifecycleHookError> {
        let lock = block_the_writers(&self.ddl).await;
        *self.lock.lock().unwrap() = Some(lock);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_user_deletion_that_ends_without_its_caller_is_audited_once() {
    let (m, postgres) = members().await;
    let user = m.user();
    let hook = Arc::new(Blocks {
        ddl: postgres.ddl_conn.clone(),
        lock: Mutex::default(),
    });
    let users = m
        .user_service()
        .with_principal_lifecycle(Arc::clone(&hook) as _);
    let (ctx, tenant) = (ctx_for_with_subject(m.tenant, ADMIN), m.tenant);
    let collected = Collected::new();

    let request = async move {
        let deleted = users.delete_user(&ctx, tenant, user).await;
        deleted.expect("nobody hears this");
    };
    collected
        .of(hang_up_while_it_waits(&postgres, request))
        .await;
    let lock = hook.lock.lock().unwrap().take().expect("the hook has run");
    lock.rollback().await.expect("unlock");

    collected.until_event("user_deprovisioned").await;
    assert_eq!(m.deletion_phase(user).await, Some(Completed));
    collected.of(m.sweep_later(user)).await;
    assert_eq!(m.deletion(user).await, None, "the record has expired");
    assert_one_line(&collected, "user_deprovision_confirmed", ADMIN);
    assert_one_line(&collected, "user_deprovisioned", ADMIN);
}

/// The provider has deleted the user, and the caller goes away before AM has
/// stored that. The sweep does the rest, and the log still says who it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_confirmation_without_its_caller_is_audited_once() {
    const EVENT: &str = "user_deprovision_confirmed";
    let (m, postgres) = members().await;
    let user = m.user();
    let (ddl, lock) = (postgres.ddl_conn.clone(), Arc::new(Mutex::new(None)));
    let keep = Arc::clone(&lock);
    m.idp.during_deletion(async move {
        let lock = block_the_writers(&ddl).await;
        *keep.lock().unwrap() = Some(lock);
    });
    let (ctx, tenant) = (ctx_for_with_subject(m.tenant, ADMIN), m.tenant);
    let users = m.user_service();
    let collected = Collected::new();

    let request = async move {
        let deleted = users.delete_user(&ctx, tenant, user).await;
        deleted.expect("nobody hears this");
    };
    collected
        .of(hang_up_while_it_waits(&postgres, request))
        .await;
    let lock = lock.lock().unwrap().take().expect("the provider was asked");
    lock.rollback().await.expect("unlock");

    collected.until_event(EVENT).await;
    assert_eq!(m.deletion_phase(user).await, Some(Confirmed));
    collected.of(m.sweep_later(user)).await;
    assert_one_line(&collected, EVENT, ADMIN);
    let log = collected.log();
    let [line] = log.events("user_deprovisioned")[..] else {
        panic!("one line, got {:?}", log.events("user_deprovisioned"));
    };
    // The sweep has written it, outside of the request.
    assert!(!line.contains("request_id="), "{line}");
    for part in [
        format!("actor_uuid={ADMIN}"),
        format!("correlation_id=\"{REQUEST}\""),
    ] {
        assert!(line.contains(&part), "no `{part}` in: {line}");
    }
}

/// The process gets its stop while the sweep forgets a deletion. Nobody would
/// find the record again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawal_without_its_pass_is_audited_once() {
    const EVENT: &str = "user_deprovision_withdrawn";
    let (m, postgres) = members().await;
    let user = m.user();
    m.start_user_deletion(user).await;
    m.age_deletion(user, SETTLE_AFTER).await;
    let collected = Collected::new();
    let lock = block_the_writers(&postgres.ddl_conn).await;
    let stop = CancellationToken::new();
    let pass = collected.spawn({
        let (m, stop) = (m.clone(), stop.clone());
        async move { m.sweep_until(&stop).await }
    });
    postgres.until_waiting(1).await;

    stop.cancel();
    pass.await.expect("the pass has stopped");
    lock.rollback().await.expect("unlock");

    collected.until_event(EVENT).await;
    assert_eq!(m.deletion(user).await, None);
    collected.of(m.sweep()).await;
    let log = collected.log();
    let [line] = log.events(EVENT)[..] else {
        panic!("one line, got {:?}", log.events(EVENT));
    };
    assert!(line.contains(&user.to_string()), "{line}");
}

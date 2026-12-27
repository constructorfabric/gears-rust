//! The connection breaks when Postgres has carried out a COMMIT and before its
//! answer arrives. The change is there, and nobody in AM knows it.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test lost_commit_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use account_management::domain::error::{DomainError, UnfinishedChange};
use account_management::domain::user::pending_deprovision::DeletionPhase;
use account_management::infra::storage::repo_impl::TenantRepoImpl;
use account_management_sdk::{
    CreateUserGroupRequest, UpdateUserGroupRequest, UserGroupWriteOptions, reason,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use toolkit_canonical_errors::CanonicalError;

use common::driver_log::{Log, logged};
use common::membership::{ADMIN, Members, assert_replayed};
use common::pg::{PgHarness, bring_up_postgres};
use common::{Harness, build_services, ctx_for_with_subject};

/// Every write that takes a turn begins with it, and no read does.
const FIRST_STATEMENT_OF_A_WRITE: &[u8] = b"SET LOCAL lock_timeout";

/// The way to the server. It breaks when the COMMIT of a write comes by for which
/// this counts down to zero.
#[derive(Clone, Default)]
struct Wire(Arc<AtomicUsize>);

impl Wire {
    /// Listen on a port of this machine and pass everything on to the server.
    async fn to(server: u16) -> (Self, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let port = listener.local_addr().expect("an address").port();
        let wire = Self::default();
        tokio::spawn({
            let wire = wire.clone();
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    let server = TcpStream::connect(("127.0.0.1", server)).await;
                    let server = server.expect("the server");
                    tokio::spawn(wire.clone().pass_on(client, server));
                }
            }
        });
        (wire, port)
    }

    /// Lose the answer to the COMMIT of this write, counted from the next one.
    fn lose(&self, write: usize) {
        self.0.store(write, Ordering::SeqCst);
    }

    /// Whether the answer to the COMMIT of the current write gets lost.
    fn is_due(&self) -> bool {
        let next = |left: usize| left.checked_sub(1);
        let before = self
            .0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, next);
        before == Ok(1)
    }

    /// Both sockets are closed at the end.
    async fn pass_on(self, mut client: TcpStream, mut server: TcpStream) {
        let contains = |sent: &[u8], text: &[u8]| sent.windows(text.len()).any(|part| part == text);
        let (mut up, mut down) = (vec![0; 1 << 16], vec![0; 1 << 16]);
        let mut writes = false;
        loop {
            tokio::select! {
                read = client.read(&mut up) => {
                    let Ok(read @ 1..) = read else { return };
                    let sent = &up[..read];
                    server.write_all(sent).await.ok();
                    writes |= contains(sent, FIRST_STATEMENT_OF_A_WRITE);
                    if writes && contains(sent, b"COMMIT") {
                        writes = false;
                        if self.is_due() {
                            // The server has carried it out.
                            server.read_u8().await.ok();
                            return;
                        }
                    }
                }
                read = server.read(&mut down) => {
                    let Ok(read @ 1..) = read else { return };
                    client.write_all(&down[..read]).await.ok();
                }
            }
        }
    }
}

/// A process whose connections go through the [`Wire`].
async fn members() -> (Members, Wire, PgHarness) {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    let (wire, port) = Wire::to(postgres.port()).await;
    let provider = postgres.pool_through(port, 4).await;
    let harness = Harness {
        repo: Arc::new(TenantRepoImpl::new(Arc::clone(&provider))),
        provider,
        outbox: Arc::clone(&postgres.outbox),
    };
    (Members::new(harness).await, wire, postgres)
}

#[track_caller]
fn assert_not_known(err: &DomainError) {
    let why = err.unfinished_change();
    assert_eq!(why, Some(UnfinishedChange::OutcomeUnknown), "{err:?}");
}

/// The only line about the event, and what it says about the outcome.
#[track_caller]
fn assert_event(log: &Log, event: &str, outcome: &str) {
    let [line] = log.events(event)[..] else {
        panic!("one line about `{event}`, got {:?}", log.events(event));
    };
    for part in [format!("outcome=\"{outcome}\""), ADMIN.to_string()] {
        assert!(line.contains(&part), "no `{part}` in: {line}");
    }
}

/// The client learns that it does not know, and how to find out. The same key
/// gives the answer of the first request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_key_tells_what_became_of_an_addition() {
    let (m, wire, _postgres) = members().await;
    let (group, user) = (m.group().await, m.user());

    wire.lose(1);
    let (added, log) = logged(m.add_with(group, user, "key")).await;

    let err = added.expect_err("no answer");
    assert_not_known(&err);
    assert!(err.to_string().contains("`Idempotency-Key`"), "{err}");
    assert_event(&log, "member_added", "failed");
    assert!(log.events("member_added")[0].contains("OUTCOME_UNKNOWN"));
    let [error] = log.errors()[..] else {
        panic!("one error, got {:?}", log.errors());
    };
    assert!(error.contains(&m.tenant.to_string()), "{error}");
    assert_eq!(m.of(group).await, [user], "the change was made");
    assert_replayed(m.add_with(group, user, "key").await);
}

/// The header belongs to the requests about user groups, and to no other.
#[track_caller]
fn assert_names_the_key<T: std::fmt::Debug>(changed: Result<T, DomainError>, expected: bool) {
    let err = changed.expect_err("no answer");
    assert_not_known(&err);
    let text = err.to_string();
    assert_eq!(text.contains("`Idempotency-Key`"), expected, "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_change_of_a_user_group_tells_how_a_key_helps() {
    let (m, wire, _postgres) = members().await;
    let (group, user) = (m.group().await, m.user());
    let (services, ctx) = (m.services(), ctx_for_with_subject(m.tenant, ADMIN));
    let groups = &services.user_group_service;
    let options = UserGroupWriteOptions::default;

    wire.lose(1);
    let new = CreateUserGroupRequest::new("Night shift");
    let created = groups.create(&ctx, m.tenant, new, options()).await;
    assert_names_the_key(created, true);

    wire.lose(1);
    let name = UpdateUserGroupRequest::new().with_name("Day shift");
    let renamed = groups.update(&ctx, m.tenant, group, 1, name, options());
    assert_names_the_key(renamed.await, true);

    wire.lose(1);
    assert_names_the_key(m.add_with(group, user, "key").await, true);

    wire.lose(1);
    assert_names_the_key(m.remove_with(group, user, None).await, true);

    wire.lose(1);
    let deleted = services
        .user_group_deletion_service
        .delete(&ctx, m.tenant, group, 2, options())
        .await;
    assert_names_the_key(deleted, true);
}

/// A repeated request finds the confirmation and writes no line about it. So this
/// line is the only one that says who has deleted the user.
///
/// The client hears that the user is deleted and the cleanup is not finished. Both are
/// certain, because the hooks have not run. Whether the confirmation is stored makes no
/// difference to the client: the same request can be repeated either way, and the sweep
/// goes on either way. So only the log says that this is not known.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_confirmation_of_a_user_deletion_is_audited_as_unknown() {
    let (m, wire, _postgres) = members().await;
    let (group, user) = (m.group().await, m.user());
    m.link(m.tenant, group, user).await;
    let (users, ctx) = (m.user_service(), ctx_for_with_subject(m.tenant, ADMIN));

    // The first write records the attempt.
    wire.lose(2);
    let (deleted, log) = logged(users.delete_user(&ctx, m.tenant, user)).await;

    let err = deleted.expect_err("no answer");
    let DomainError::UserCleanupPending { cause, .. } = &err else {
        panic!("the user is deleted: {err:?}");
    };
    assert_not_known(cause);
    let [line] = log.lines_of("am.lifecycle")[..] else {
        panic!("one line, got {:?}", log.lines_of("am.lifecycle"));
    };
    assert!(line.contains(&cause.for_log().to_string()), "{line}");
    let answer = CanonicalError::from(err);
    assert_eq!(answer.status_code(), 503);
    let CanonicalError::ServiceUnavailable { ctx: told, .. } = &answer else {
        panic!("{answer:?}");
    };
    let reason = reason::unavailable::USER_DELETED_CLEANUP_PENDING;
    assert_eq!(told.reason.as_deref(), Some(reason));
    assert_event(&log, "user_deprovision_confirmed", "unknown");
    assert_eq!(m.deletion_phase(user).await, Some(DeletionPhase::Confirmed));
    assert!(m.of(group).await.is_empty(), "the change was made");
    let (repeated, log) = logged(users.delete_user(&ctx, m.tenant, user)).await;
    repeated.expect("the deletion is finished");
    assert!(log.events("user_deprovision_confirmed").is_empty());
    assert_event(&log, "user_deprovisioned", "ok");
}

/// The sweep does not find a completed record again, so nobody else would write
/// that the deletion is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_end_of_a_user_deletion_is_audited_as_unknown() {
    let (m, wire, _postgres) = members().await;
    let user = m.user();
    let (users, ctx) = (m.user_service(), ctx_for_with_subject(m.tenant, ADMIN));

    wire.lose(3);
    let (deleted, log) = logged(users.delete_user(&ctx, m.tenant, user)).await;

    deleted.expect("nothing is left to do for the caller");
    assert_event(&log, "user_deprovision_confirmed", "ok");
    assert_event(&log, "user_deprovisioned", "unknown");
    assert_eq!(m.deletion_phase(user).await, Some(DeletionPhase::Completed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_deletion_of_a_tenant_is_audited_as_unknown() {
    const EVENT: &str = "soft_delete_requested";
    let (m, wire, _postgres) = members().await;
    let service = build_services(&m.harness).tenant_service;
    let ctx = ctx_for_with_subject(m.tenant, ADMIN);

    wire.lose(1);
    let (deleted, log) = logged(service.delete_tenant(&ctx, m.child)).await;

    assert_names_the_key(deleted, false);
    assert_event(&log, EVENT, "unknown");
    let (repeated, log) = logged(service.delete_tenant(&ctx, m.child)).await;
    repeated.expect("it is deleted");
    assert!(log.events(EVENT).is_empty(), "a repetition is silent");
}

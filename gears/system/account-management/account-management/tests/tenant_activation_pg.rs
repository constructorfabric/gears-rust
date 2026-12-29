//! What Postgres does when the activation of a tenant and its compensation meet
//! (`TenantRepo::claim_provisioning`), and what the caller of `create_tenant`
//! gets when the answer to the COMMIT of the activation is lost.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test tenant_activation_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use account_management::domain::tenant::TenantRepo;
use account_management::domain::tenant::compensation::{CompensationClaim, claim_or_put_back};
use account_management_sdk::{
    CreateTenantRequest, IdpDeprovisionFailure, IdpDeprovisionTenantRequest, IdpPluginClient,
    IdpProvisionFailure, IdpProvisionResult, IdpProvisionTenantRequest,
    TenantStatus as PublicTenantStatus,
};
use async_trait::async_trait;
use gts::GtsTypeId;
use parking_lot::Mutex;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement, TransactionTrait};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use common::pg::{PgHarness, bring_up_postgres};
use common::provisioning_claim::{
    assert_a_claimed_row_is_not_activated, assert_a_removed_row_is_put_back,
    assert_a_row_put_back_is_held, assert_a_row_without_a_place_is_not_put_back,
    assert_created_at_tells_the_row, assert_only_a_free_provisioning_row_is_claimed,
};
use common::*;

async fn postgres() -> PgHarness {
    bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)")
}

fn harness(h: &PgHarness) -> Harness {
    Harness {
        repo: Arc::clone(&h.repo),
        provider: Arc::clone(&h.provider),
    }
}

// ---------------------------------------------------------------------
// The claim
// ---------------------------------------------------------------------

#[tokio::test]
async fn pg_only_a_free_provisioning_row_is_claimed() {
    let h = postgres().await;
    assert_only_a_free_provisioning_row_is_claimed(&harness(&h)).await;
}

#[tokio::test]
async fn pg_created_at_tells_the_row() {
    let h = postgres().await;
    assert_created_at_tells_the_row(&harness(&h)).await;
}

#[tokio::test]
async fn pg_a_claimed_row_is_not_activated() {
    let h = postgres().await;
    assert_a_claimed_row_is_not_activated(&harness(&h)).await;
}

#[tokio::test]
async fn pg_a_removed_row_is_put_back() {
    let h = postgres().await;
    assert_a_removed_row_is_put_back(&harness(&h)).await;
}

#[tokio::test]
async fn pg_a_row_put_back_is_held() {
    let h = postgres().await;
    assert_a_row_put_back_is_held(&harness(&h)).await;
}

#[tokio::test]
async fn pg_a_row_without_a_place_is_not_put_back() {
    let h = postgres().await;
    assert_a_row_without_a_place_is_not_put_back(&harness(&h)).await;
}

/// Wait until a session waits for a lock.
async fn until_a_session_waits(conn: &DatabaseConnection) {
    let waiting = "SELECT 1 AS one FROM pg_stat_activity WHERE wait_event_type = 'Lock'";
    let waiting = Statement::from_string(conn.get_database_backend(), waiting);
    let seen = tokio::time::timeout(Duration::from_secs(20), async {
        while conn
            .query_one_raw(waiting.clone())
            .await
            .expect("query")
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    seen.await.expect("the claim waits for the row");
}

/// The transaction of an activation still holds the row, as it does while its
/// COMMIT is on the way. The claim waits for its end and answers after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_the_claim_waits_for_an_activation_in_flight() {
    let h = postgres().await;
    let root = Uuid::new_v4();
    seed_root(&harness(&h), root).await;

    for activated in [true, false] {
        let now = OffsetDateTime::now_utc();
        let (child, worker) = (Uuid::new_v4(), Uuid::new_v4());
        let (name, parent) = (child.to_string(), Some(root));
        insert_provisioning_tenant(&h.provider, child, parent, &name, 1, now, None, None, None)
            .await
            .expect("seed");
        // A session of its own that stops between the write and the COMMIT.
        let activation = h.ddl_conn.begin().await.expect("begin");
        let activate = format!("UPDATE tenants SET status = {ACTIVE} WHERE id = '{child}'");
        let written = activation.execute_unprepared(&activate).await;
        assert_eq!(written.expect("activate").rows_affected(), 1);

        let repo = Arc::clone(&h.repo);
        let claim = tokio::spawn(async move {
            repo.claim_provisioning(&allow_all(), child, now, worker, now)
                .await
        });
        until_a_session_waits(&h.ddl_conn).await;
        if activated {
            activation.commit().await.expect("commit");
        } else {
            activation.rollback().await.expect("rollback");
        }

        let claimed = claim.await.expect("join").expect("claim");
        assert_eq!(claimed, !activated);
        let row = fetch_tenant(&h.provider, child).await.expect("fetch");
        let holder = (!activated).then_some(worker);
        assert_eq!(row.expect("row").claimed_by, holder);
    }
}

/// The connection of the activation is broken, and its transaction stays open on
/// the server. The saga gives up, and what it has sent leaves no claim behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_a_saga_does_not_wait_for_a_stuck_activation() {
    let h = postgres().await;
    let am = harness(&h);
    let root = Uuid::new_v4();
    seed_root(&am, root).await;
    let now = OffsetDateTime::now_utc();
    let (child, parent) = (Uuid::new_v4(), Some(root));
    insert_provisioning_tenant(
        &h.provider,
        child,
        parent,
        "child",
        1,
        now,
        None,
        None,
        None,
    )
    .await
    .expect("seed");
    let row = h.repo.find_by_id(&allow_all(), child).await.expect("read");
    let row = row.expect("row");
    let stuck = h.ddl_conn.begin().await.expect("begin");
    let activate = format!("UPDATE tenants SET status = {ACTIVE} WHERE id = '{child}'");
    stuck.execute_unprepared(&activate).await.expect("activate");

    let claim = claim_or_put_back(&*h.repo, &row, None, Duration::from_secs(1));
    let claim = tokio::time::timeout(Duration::from_secs(10), claim).await;

    let claim = claim.expect("the saga gives up");
    assert!(claim.is_err(), "nobody knows the outcome, got {claim:?}");
    stuck.rollback().await.expect("rollback");
    let claim = claim_or_put_back(&*h.repo, &row, None, Duration::from_secs(10)).await;
    let claim = claim.expect("claim");
    assert!(
        matches!(claim, CompensationClaim::Claimed(_)),
        "got {claim:?}"
    );
}

// ---------------------------------------------------------------------
// The lost answer
// ---------------------------------------------------------------------

/// Only the activation of a tenant writes such rows.
const ACTIVATION: &[u8] = b"INSERT INTO \"tenant_closure\"";
const COMMIT: &[u8] = b"COMMIT";

/// Where the first `text` in `sent` ends.
fn end_of(text: &[u8], sent: &[u8]) -> Option<usize> {
    let start = sent.windows(text.len()).position(|part| part == text)?;
    Some(start + text.len())
}

/// The way to the server. It can break once Postgres has carried out the COMMIT
/// of an activation and before its answer arrives.
#[derive(Clone, Default)]
struct Wire {
    loses_an_answer: Arc<AtomicBool>,
}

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

    /// Lose the answer to the COMMIT of the next activation.
    fn lose_the_next_answer(&self) {
        self.loses_an_answer.store(true, Ordering::SeqCst);
    }

    fn has_lost_it(&self) -> bool {
        !self.loses_an_answer.load(Ordering::SeqCst)
    }

    /// Both sockets are closed at the end.
    async fn pass_on(self, mut client: TcpStream, mut server: TcpStream) {
        let (mut up, mut down) = (vec![0; 1 << 16], vec![0; 1 << 16]);
        // What is looked for next, and what was sent since the last find. A read
        // can end in the middle of it.
        let (mut wanted, mut sent) = (ACTIVATION, Vec::new());
        loop {
            tokio::select! {
                read = client.read(&mut up) => {
                    let Ok(read @ 1..) = read else { return };
                    server.write_all(&up[..read]).await.ok();
                    sent.extend_from_slice(&up[..read]);
                    while let Some(end) = end_of(wanted, &sent) {
                        sent.drain(..end);
                        if wanted == ACTIVATION {
                            wanted = COMMIT;
                            continue;
                        }
                        wanted = ACTIVATION;
                        if self.loses_an_answer.swap(false, Ordering::SeqCst) {
                            // The server has carried it out.
                            server.read_u8().await.ok();
                            return;
                        }
                    }
                    sent.drain(..sent.len().saturating_sub(wanted.len()));
                }
                read = server.read(&mut down) => {
                    let Ok(read @ 1..) = read else { return };
                    client.write_all(&down[..read]).await.ok();
                }
            }
        }
    }
}

/// An identity provider that knows which tenants it has.
#[derive(Default)]
struct TenantsAtTheIdp(Mutex<HashSet<Uuid>>);

#[async_trait]
impl IdpPluginClient for TenantsAtTheIdp {
    async fn provision_tenant(
        &self,
        _ctx: &SecurityContext,
        req: &IdpProvisionTenantRequest,
    ) -> Result<IdpProvisionResult, IdpProvisionFailure> {
        self.0.lock().insert(req.tenant_id);
        Ok(IdpProvisionResult::new(None))
    }

    async fn deprovision_tenant(
        &self,
        _ctx: &SecurityContext,
        req: &IdpDeprovisionTenantRequest,
    ) -> Result<(), IdpDeprovisionFailure> {
        self.0.lock().remove(&req.tenant_context.tenant_id);
        Ok(())
    }
}

/// The COMMIT of the activation is stored and the connection closes before the
/// answer. The tenant is active, so it keeps its part at the identity provider,
/// and the caller gets the tenant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_a_tenant_survives_the_lost_answer_of_its_activation() {
    let h = postgres().await;
    let root = Uuid::new_v4();
    seed_root(&harness(&h), root).await;
    let (wire, port) = Wire::to(h.port).await;
    let am = h.harness_through(port).await.expect("connect");
    let idp = Arc::new(TenantsAtTheIdp::default());
    let services = build_services_with(&am, idp.clone(), empty_metadata_registry());
    let service = &services.tenant_service;
    let (ctx, child) = (ctx_for(root), Uuid::new_v4());

    wire.lose_the_next_answer();
    let new =
        CreateTenantRequest::new(child, root, "child", GtsTypeId::new(HARNESS_TENANT_TYPE_ID));
    let created = service.create_tenant(&ctx, new).await;

    assert!(wire.has_lost_it(), "the test has lost no answer");
    let created = created.expect("the caller gets the tenant");
    assert_eq!(created.id.0, child);
    assert_eq!(created.status, PublicTenantStatus::Active);
    assert!(idp.0.lock().contains(&child), "the identity provider part");
    let row = fetch_tenant(&h.provider, child).await.expect("fetch");
    let row = row.expect("row");
    assert_eq!((row.status, row.claimed_by), (ACTIVE, None));
    let read = service.get_tenant(&ctx, child).await.expect("read");
    assert_eq!(read, created);
}

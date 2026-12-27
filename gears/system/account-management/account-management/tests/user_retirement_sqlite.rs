//! The deletion of a user, with the sweep and its report of links without a
//! user, on `SQLite`. The scenarios are in `common/user_retirement.rs` and
//! `common/orphans.rs` and run on Postgres too.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;
#[path = "common/process.rs"]
mod process;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management::domain::after_commit::AfterCommit;
use account_management::domain::error::DomainError;
use account_management::domain::ports::metrics::OrphanCheckOutcome::Failed;
use account_management::domain::ports::metrics::RetirementPassOutcome::{CutOff, Done, Held, Lost};
use account_management::domain::ports::metrics::{RetirementMetricsPort, RetirementPassOutcome};
use account_management::domain::user::pending_deprovision::{
    AttemptId, Confirmation, DeletionBacklog, DeletionPhase, PendingDeletion,
    PendingDeprovisionRepo, SETTLE_AFTER,
};
use account_management::domain::user_group::audit::RequestedBy;
use account_management::domain::user_group::deletion::model::IDLE_AFTER;
use account_management::infra::lease::{CoordError, LeaseManager};
use account_management::infra::retirement::LEASE_KEY;
use account_management::infra::storage::entity::{
    am_leases, user_group_operations, user_group_removals,
};
use account_management::infra::storage::repo_impl::PendingDeprovisionRepoImpl;
use async_trait::async_trait;
use futures::future::BoxFuture;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, EntityTrait, QueryFilter};
use serde_json::json;
use time::OffsetDateTime;
use tokio::sync::{Notify, oneshot};
use tokio::time::{Instant, advance, pause, resume};
use tokio_util::sync::CancellationToken;
use toolkit_db::secure::{SecureEntityExt, SecureUpdateExt, secure_insert};
use tracing::Instrument;
use tracing_test::traced_test;
use uuid::Uuid;

use common::groups::insert_groups;
use common::membership::{Members, TestIdp, assert_fresh};
use common::orphans::Counted;
use common::{Harness, allow_all};
use process::{Data, Process};

/// With one connection a deletion can only succeed if it holds none while it
/// asks the identity provider and calls the hooks.
mod with_one_connection {
    use crate::common::{Harness, setup_sqlite};

    async fn database() -> (Harness, ()) {
        (setup_sqlite().await.expect("setup_sqlite"), ())
    }

    user_retirement_scenarios!(database);
    orphan_scenarios!(database);
}

/// With many connections the writers meet in the database.
mod with_many_connections {
    use crate::common::{Harness, setup_sqlite_file};

    async fn database() -> (Harness, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
        (harness, dir)
    }

    user_retirement_scenarios!(database);
    orphan_scenarios!(database);
}

/// The sweep starts a pass each minute, and not before the last one is over. The
/// provider never answers the report. The unfinished deletions are done at once,
/// and the pass is over early enough for the next ones.
#[tokio::test]
async fn a_report_without_an_answer_holds_up_neither_this_pass_nor_the_next_one() {
    let harness = common::setup_sqlite().await.expect("setup_sqlite");
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    let unfinished = m.group().await;
    assert_fresh(m.add(group, user).await);
    m.leave_deletion_unfinished(unfinished).await;
    m.age_group_deletions(IDLE_AFTER).await;
    let (asked, is_asked) = oneshot::channel();
    m.idp.meanwhile(async move {
        asked.send(()).expect("the test waits");
        std::future::pending::<()>().await;
    });
    let counted = Arc::new(Counted::default());
    let report = m.orphan_report(Arc::clone(&counted) as _, 20);
    let pass = tokio::spawn({
        let m = m.clone();
        async move { m.sweep_with(report, &CancellationToken::new()).await }
    });
    is_asked.await.expect("the report asks the provider");
    let begin = Instant::now();
    while m.group_exists(unfinished).await {
        assert!(begin.elapsed() < Duration::from_secs(20), "it is held up");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!pass.is_finished(), "the report still waits");

    // The database works in real time, so the clock only makes one jump.
    pause();
    advance(Duration::from_secs(40)).await;
    resume();

    let ended = tokio::time::timeout(Duration::from_secs(10), pass).await;
    ended.expect("over before the next pass").expect("join");
    counted.assert(&[(Failed, 1)]);
    assert_eq!(m.of(group).await, [user]);
}

/// What the sweep finds in the store, with something that happens on the way.
struct Watched {
    records: PendingDeprovisionRepoImpl,
    /// Each pass begins with this.
    pass_begins: Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>,
    /// A record is put behind the others.
    postponing: Notify,
    /// How often a count has begun and how often one has ended, and how long
    /// the database needs for one.
    counts: AtomicUsize,
    counted: AtomicUsize,
    a_count_takes: Duration,
}

impl Watched {
    fn new(m: &Members) -> Self {
        Self {
            records: m.deletions(),
            pass_begins: Box::new(|| Box::pin(async {})),
            postponing: Notify::new(),
            counts: AtomicUsize::new(0),
            counted: AtomicUsize::new(0),
            a_count_takes: Duration::ZERO,
        }
    }
}

#[async_trait]
impl PendingDeprovisionRepo for Watched {
    async fn begin(
        &self,
        _: Uuid,
        _: Uuid,
        _: AttemptId,
        _: &RequestedBy,
    ) -> Result<(), DomainError> {
        unreachable!("the sweep begins no deletion")
    }

    async fn find(&self, _: Uuid, _: Uuid) -> Result<Option<PendingDeletion>, DomainError> {
        unreachable!("the report about members is off")
    }

    async fn refused(&self, _: Uuid, _: Uuid, _: AttemptId) -> Result<bool, DomainError> {
        unreachable!("the sweep asks for no deletion")
    }

    async fn confirmed(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        requested_by: Option<RequestedBy>,
        after_commit: AfterCommit,
    ) -> Result<Confirmation, DomainError> {
        let records = &self.records;
        records
            .confirmed(tenant_id, user_id, requested_by, after_commit)
            .await
    }

    async fn completed(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        after_commit: AfterCommit,
    ) -> Result<bool, DomainError> {
        let records = &self.records;
        records.completed(tenant_id, user_id, after_commit).await
    }

    async fn unfinished(
        &self,
        phase: DeletionPhase,
        idle_for: Duration,
        limit: u64,
    ) -> Result<Vec<PendingDeletion>, DomainError> {
        self.records.unfinished(phase, idle_for, limit).await
    }

    async fn not_deleted(
        &self,
        row: &PendingDeletion,
        after_commit: AfterCommit,
    ) -> Result<bool, DomainError> {
        self.records.not_deleted(row, after_commit).await
    }

    /// Never ends, like a change of a tenant whose row somebody holds.
    async fn postpone(&self, _: &PendingDeletion) -> Result<(), DomainError> {
        self.postponing.notify_one();
        std::future::pending().await
    }

    async fn delete_expired(&self, limit: u64) -> Result<u64, DomainError> {
        (self.pass_begins)().await;
        self.records.delete_expired(limit).await
    }

    async fn backlog(&self) -> Result<DeletionBacklog, DomainError> {
        self.counts.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.a_count_takes).await;
        let backlog = self.records.backlog().await;
        self.counted.fetch_add(1, Ordering::SeqCst);
        backlog
    }
}

/// The time of the pass limits what it does with a record, and also what comes
/// after that. Otherwise the renewal would keep the lease for ever, and no
/// replica would finish a deletion any more.
#[tokio::test]
#[traced_test]
async fn a_pass_that_hangs_gives_the_lease_back() {
    let harness = common::setup_sqlite().await.expect("setup_sqlite");
    let m = Members::new(harness).await;
    let user = m.user();
    m.start_user_deletion(user).await;
    m.age_deletion(user, SETTLE_AFTER).await;
    m.idp.set_down(true);
    let deletions = Arc::new(Watched::new(&m));
    let leases = LeaseManager::new(m.harness.provider.db());
    let passes = Arc::new(Passes::default());
    let sweep = m.replica_with(
        Arc::clone(&deletions) as _,
        leases.clone(),
        Arc::clone(&passes) as _,
    );
    let pass = tokio::spawn(async move { sweep.pass(&CancellationToken::new()).await });
    deletions.postponing.notified().await;
    let held = leases.acquire(LEASE_KEY, Duration::from_mins(1)).await;
    assert!(matches!(held, Err(CoordError::LeaseHeld)), "{held:?}");

    // As in the test above.
    pause();
    advance(Duration::from_mins(4)).await;
    resume();

    let ended = tokio::time::timeout(Duration::from_secs(10), pass).await;
    ended.expect("the pass ends").expect("join");
    let next = leases.acquire(LEASE_KEY, Duration::from_mins(1)).await;
    next.expect("the lease is free");
    assert!(logs_contain("cut_off=[\"user deletions\"]"));
    assert_eq!(passes.take(), [CutOff]);
}

/// How the passes of a replica have ended.
#[derive(Default)]
struct Passes(Mutex<Vec<RetirementPassOutcome>>);

impl Passes {
    fn take(&self) -> Vec<RetirementPassOutcome> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl RetirementMetricsPort for Passes {
    fn retirement_sweep_pass(&self, outcome: RetirementPassOutcome) {
        self.0.lock().unwrap().push(outcome);
    }
}

/// "Nothing to do" and "nobody sweeps" must not look the same.
#[tokio::test]
#[traced_test]
async fn a_pass_is_counted_by_the_way_it_ends() {
    let harness = common::setup_sqlite().await.expect("setup_sqlite");
    let m = Members::new(harness).await;
    let leases = LeaseManager::new(m.harness.provider.db());
    let passes = Arc::new(Passes::default());
    let replica = |deletions: Watched, leases: &LeaseManager| {
        m.replica_with(
            Arc::new(deletions),
            leases.clone(),
            Arc::clone(&passes) as _,
        )
    };
    let go_on = CancellationToken::new();

    let healthy = replica(Watched::new(&m), &leases);
    assert!(healthy.pass(&go_on).await);
    assert_eq!(passes.take(), [Done]);

    let held = leases.acquire(LEASE_KEY, Duration::from_mins(1)).await;
    let held = held.expect("the lease is free");
    assert!(!healthy.pass(&go_on).await);
    assert_eq!(passes.take(), [Held]);
    held.release().await.expect("release");

    let stop = CancellationToken::new();
    stop.cancel();
    assert!(healthy.pass(&stop).await);
    assert_eq!(passes.take(), [], "the process stops");

    let mut deletions = Watched::new(&m);
    deletions.pass_begins = Box::new(|| Box::pin(async { panic!("a defect") }));
    assert!(replica(deletions, &leases).pass(&go_on).await);
    assert_eq!(passes.take(), [RetirementPassOutcome::Failed]);

    let without_tables = common::pool("sqlite::memory:", 1).await;
    let no_leases = LeaseManager::new(without_tables.db());
    let nobody = replica(Watched::new(&m), &no_leases);
    assert!(!nobody.pass(&go_on).await);
    assert_eq!(passes.take(), [RetirementPassOutcome::Failed]);
    logs_assert(|lines| {
        let is_error =
            |line: &&&str| line.contains("ERROR") && line.contains("could not take its lease");
        match lines.iter().filter(is_error).count() {
            1 => Ok(()),
            n => Err(format!("{n} errors about the lease")),
        }
    });
}

/// The process has stood still for longer than the lease, and another replica has
/// taken it over. The pass must not go on beside the one of that replica.
#[tokio::test]
#[traced_test]
async fn a_pass_that_loses_its_lease_ends_and_is_counted_apart() {
    let harness = common::setup_sqlite().await.expect("setup_sqlite");
    let m = Members::new(harness).await;
    let (begun, passes) = (Arc::new(Notify::new()), Arc::new(Passes::default()));
    let mut deletions = Watched::new(&m);
    deletions.pass_begins = {
        let begun = Arc::clone(&begun);
        Box::new(move || {
            begun.notify_one();
            Box::pin(std::future::pending())
        })
    };
    let leases = LeaseManager::new(m.harness.provider.db());
    let sweep = m.replica_with(Arc::new(deletions), leases, Arc::clone(&passes) as _);
    let pass = tokio::spawn(async move { sweep.pass(&CancellationToken::new()).await });
    begun.notified().await;

    let peer = Uuid::new_v4();
    let conn = m.harness.provider.conn().expect("conn");
    let taken = am_leases::Entity::update_many()
        .col_expr(am_leases::Column::LockedBy, Expr::value(peer))
        .filter(am_leases::Column::Key.eq(LEASE_KEY))
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await;
    assert_eq!(taken.expect("take the lease over").rows_affected, 1);
    // The next renewal is due after a third of the minute.
    pause();
    advance(Duration::from_secs(21)).await;
    resume();

    let ended = tokio::time::timeout(Duration::from_secs(10), pass).await;
    ended.expect("the pass ends").expect("join");
    assert_eq!(passes.take(), [Lost]);
    assert!(logs_contain("has lost its lease"));
}

/// A defect in one part takes neither the others nor the lease along, and the next
/// pass comes.
#[tokio::test]
#[traced_test]
async fn a_part_that_panics_ends_alone() {
    let harness = common::setup_sqlite().await.expect("setup_sqlite");
    let m = Members::new(harness).await;
    let unfinished = m.group().await;
    m.leave_deletion_unfinished(unfinished).await;
    m.age_group_deletions(IDLE_AFTER).await;
    let mut deletions = Watched::new(&m);
    deletions.pass_begins = Box::new(|| Box::pin(async { panic!("a defect") }));
    let sweep = m.replica(Arc::new(deletions));

    assert!(sweep.pass(&CancellationToken::new()).await, "its own pass");

    assert!(!m.group_exists(unfinished).await, "the other part goes on");
    let leases = LeaseManager::new(m.harness.provider.db());
    let next = leases.acquire(LEASE_KEY, Duration::from_mins(1)).await;
    next.expect("the lease is free");
    logs_assert(|lines| {
        let is_error = |line: &&&str| line.contains("ERROR") && line.contains("has panicked");
        match lines.iter().filter(is_error).collect::<Vec<_>>()[..] {
            [line] if line.contains("part=\"user deletions\"") => Ok(()),
            ref other => Err(format!("one error, got {other:?}")),
        }
    });
}

/// Each pass takes longer than the minute between two of them. The replica that
/// has begun must not go on without a break: the other one can be the only one
/// that has the right grant mode, or that reaches the provider.
#[tokio::test]
async fn replicas_with_long_passes_take_turns() {
    const PASS: Duration = Duration::from_secs(70);
    let harness = common::setup_sqlite().await.expect("setup_sqlite");
    let m = Members::new(harness).await;
    let clock = Clock::stop();
    let begun = Arc::new(Mutex::new(Vec::new()));
    let stop = CancellationToken::new();
    let replica = |name: &'static str| {
        let begun = Arc::clone(&begun);
        let mut deletions = Watched::new(&m);
        deletions.pass_begins = Box::new(move || {
            begun.lock().unwrap().push(name);
            Box::pin(tokio::time::sleep(PASS))
        });
        let (sweep, stop) = (m.replica(Arc::new(deletions)), stop.clone());
        tokio::spawn(async move { sweep.run(&stop).await })
    };

    let first = replica("first");
    clock.advance(Duration::from_secs(30)).await;
    let second = replica("second");
    clock.advance(Duration::from_mins(10)).await;
    stop.cancel();

    first.await.expect("join");
    second.await.expect("join");
    let begun = begun.lock().unwrap().clone();
    for turn in begun.windows(2) {
        assert_ne!(turn[0], turn[1], "{begun:?}");
    }
    assert!(begun.len() >= 6, "{begun:?}");
}

/// A replica whose database needs `a_count_takes` to count the unfinished
/// deletions.
struct SlowCounts {
    deletions: Arc<Watched>,
    passes: Arc<AtomicUsize>,
    stop: CancellationToken,
    replica: tokio::task::JoinHandle<()>,
}

impl SlowCounts {
    fn start(m: &Members, a_count_takes: Duration) -> Self {
        let passes = Arc::new(AtomicUsize::new(0));
        let mut deletions = Watched::new(m);
        deletions.a_count_takes = a_count_takes;
        deletions.pass_begins = {
            let passes = Arc::clone(&passes);
            Box::new(move || {
                passes.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {})
            })
        };
        let deletions = Arc::new(deletions);
        let stop = CancellationToken::new();
        let replica = {
            let (sweep, stop) = (m.replica(Arc::clone(&deletions) as _), stop.clone());
            tokio::spawn(async move { sweep.run(&stop).await }.in_current_span())
        };
        Self {
            deletions,
            passes,
            stop,
            replica,
        }
    }

    fn passes(&self) -> usize {
        self.passes.load(Ordering::SeqCst)
    }

    /// How many counts have begun and ended.
    fn counts(&self) -> (usize, usize) {
        let Watched {
            counts, counted, ..
        } = &*self.deletions;
        (
            counts.load(Ordering::SeqCst),
            counted.load(Ordering::SeqCst),
        )
    }
}

/// The read of a count holds a connection until somebody takes the answer. So it
/// must not wait for the next minute, or for the end of a pass.
#[tokio::test]
async fn a_slow_count_is_over_as_soon_as_the_database_answers() {
    let harness = common::setup_sqlite().await.expect("setup_sqlite");
    let m = Members::new(harness).await;
    let clock = Clock::stop();
    let slow = SlowCounts::start(&m, Duration::from_secs(15));

    clock.advance(Duration::from_secs(5)).await;
    assert_eq!(slow.passes(), 1, "the sweep does not wait for it");
    assert_eq!(slow.counts(), (1, 0));
    clock.advance(Duration::from_secs(25)).await;
    assert_eq!(slow.counts(), (1, 1), "before the next minute");

    slow.stop.cancel();
    slow.replica.await.expect("join");
}

/// A database that does not answer about the gauges must not keep the replica
/// from its work, and it must not get one more question each minute.
#[tokio::test]
#[traced_test]
async fn a_count_that_hangs_does_not_stop_the_sweep() {
    let harness = common::setup_sqlite().await.expect("setup_sqlite");
    let m = Members::new(harness).await;
    let clock = Clock::stop();
    let slow = SlowCounts::start(&m, Duration::MAX);

    clock.advance(Duration::from_secs(355)).await;
    slow.stop.cancel();
    clock.advance(Duration::from_secs(1)).await;

    assert!(slow.replica.is_finished(), "it stops at once");
    assert!(slow.passes() >= 5, "{}", slow.passes());
    assert_eq!(slow.counts(), (1, 0), "one question");
    logs_assert(|lines| {
        let warning = |line: &&&str| line.contains("could not be counted in time");
        match lines.iter().filter(warning).count() {
            1 => Ok(()),
            n => Err(format!("{n} warnings about one question")),
        }
    });
}

/// A clock that only moves when the test says so. The database works in real
/// time meanwhile.
struct Clock {
    /// Tokio moves a stopped clock by itself when it has nothing to do, except
    /// while a blocking task runs. This one runs until the clock is dropped.
    _still: std::sync::mpsc::Sender<()>,
}

impl Clock {
    fn stop() -> Self {
        let (still, dropped) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || dropped.recv());
        pause();
        Self { _still: still }
    }

    /// In steps of a second, each with time for the database.
    async fn advance(&self, by: Duration) {
        for _ in 0..by.as_secs() {
            advance(Duration::from_secs(1)).await;
            let database = || std::thread::sleep(Duration::from_millis(2));
            let worked = tokio::task::spawn_blocking(database).await;
            worked.expect("sleep");
        }
    }
}

/// The retention of the running gear removes what no request can need any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_process_forgets_old_removals_and_expired_answers() {
    let data = Data::new();
    let process = Process {
        retention: json!({ "tick_secs": 1 }),
        ..Process::without_authority("disabled")
    };
    data.run(&process).await.expect("start");

    let check = data.in_am(async |am: &Harness| {
        let tenant = Uuid::new_v4();
        common::seed_root(am, tenant).await;
        let group = insert_groups(&am.provider, tenant, 1, &[]).await[0];
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        let run = data.run_while(&process, async |_| {
            // Not before the first tick, which comes at once.
            for (user, minutes) in [(old, 6), (new, 1)] {
                insert_removal(am, tenant, group, user, minutes).await;
            }
            for (key, minutes) in [("old", -1), ("new", 1)] {
                insert_answer(am, tenant, key, minutes).await;
            }
            let forgotten = async {
                loop {
                    let left = (removals(am).await, answers(am).await);
                    if left.0.len() + left.1.len() == 2 {
                        return left;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(20), forgotten).await
        });
        let left = run.await.expect("start").expect("a tick removes them");
        assert_eq!(left, (vec![new], vec!["new".to_owned()]));
    });
    check.await;
}

async fn insert_removal(am: &Harness, tenant: Uuid, group: Uuid, user: Uuid, minutes_ago: i64) {
    let row = user_group_removals::ActiveModel {
        tenant_id: ActiveValue::Set(tenant),
        group_id: ActiveValue::Set(group),
        user_id: ActiveValue::Set(user),
        revision: ActiveValue::Set(1),
        removed_at: ActiveValue::Set(
            OffsetDateTime::now_utc() - time::Duration::minutes(minutes_ago),
        ),
    };
    let conn = am.provider.conn().expect("conn");
    let inserted = secure_insert::<user_group_removals::Entity>(row, &allow_all(), &conn).await;
    inserted.expect("insert a removal");
}

/// A stored answer that expires in so many minutes.
async fn insert_answer(am: &Harness, tenant: Uuid, key: &str, minutes: i64) {
    let now = OffsetDateTime::now_utc();
    let row = user_group_operations::ActiveModel {
        operation_id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(tenant),
        group_id: ActiveValue::Set(Uuid::new_v4()),
        operation: ActiveValue::Set("member_added".to_owned()),
        target: ActiveValue::Set(String::new()),
        actor_id: ActiveValue::Set(Uuid::nil()),
        actor_type: ActiveValue::Set(None),
        actor_tenant_id: ActiveValue::Set(tenant),
        correlation_id: ActiveValue::Set(None),
        replay_key: ActiveValue::Set(Some(key.to_owned())),
        payload_hash: ActiveValue::Set(Some(vec![0; 32])),
        state: ActiveValue::Set(1),
        outcome: ActiveValue::Set(None),
        response: ActiveValue::Set(Some(json!({}))),
        monitor_id: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        expires_at: ActiveValue::Set(Some(now + time::Duration::minutes(minutes))),
    };
    let conn = am.provider.conn().expect("conn");
    let inserted = secure_insert::<user_group_operations::Entity>(row, &allow_all(), &conn).await;
    inserted.expect("insert an answer");
}

/// The users of the stored removals.
async fn removals(am: &Harness) -> Vec<Uuid> {
    let conn = am.provider.conn().expect("conn");
    let rows = user_group_removals::Entity::find()
        .secure()
        .scope_with(&allow_all())
        .all(&conn)
        .await;
    let rows = rows.expect("read the removals").into_iter();
    rows.map(|row| row.user_id).collect()
}

/// The keys of the stored answers.
async fn answers(am: &Harness) -> Vec<String> {
    let conn = am.provider.conn().expect("conn");
    let rows = user_group_operations::Entity::find()
        .secure()
        .scope_with(&allow_all())
        .all(&conn)
        .await;
    let rows = rows.expect("read the answers").into_iter();
    rows.filter_map(|row| row.replay_key).collect()
}

/// The report belongs to the sweep of the running gear, and its size comes from
/// the configuration.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_process_checks_as_many_members_as_it_is_told_to() {
    let data = Data::new();
    let idp = Arc::new(TestIdp::default());
    let checking = |members: u32| Process {
        user_groups: json!({ "orphan_check_batch": members }),
        idp: Some(Arc::clone(&idp) as _),
        ..Process::without_authority("disabled")
    };
    data.run(&checking(2)).await.expect("start");
    assert_eq!(idp.reads(), 0, "there is no member yet");
    let tenant = Uuid::new_v4();
    let members: Vec<_> = (0..5).map(|_| idp.user(tenant)).collect();
    let seed = async |am: &Harness| {
        common::seed_root(am, tenant).await;
        insert_groups(&am.provider, tenant, 2, &members).await;
    };
    data.in_am(seed).await;

    let process = checking(2);
    let first_pass = data.run_while(&process, async |_| {
        let checked = async {
            while idp.reads() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), checked).await
    });

    let in_time = first_pass.await.expect("start");
    in_time.expect("the first pass comes at once");
    assert_eq!(idp.reads(), 2, "and the next one after a minute");
}

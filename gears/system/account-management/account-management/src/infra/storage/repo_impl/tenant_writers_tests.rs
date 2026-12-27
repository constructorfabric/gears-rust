#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

use super::{LONGEST_WRITE, Made, TenantWriters, TxError, longest_statement, places};
use crate::domain::after_commit::CommitOutcome;
use crate::domain::error::{DomainError, UnfinishedChange};
use crate::test_support::driver_error::{connection_lost, refused};
use crate::test_support::event_lines::contains_all;

const TENANT: Uuid = Uuid::from_u128(0xA);
const OTHER_TENANT: Uuid = Uuid::from_u128(0xB);
const WAIT: Duration = Duration::from_secs(10);

/// With places for the writers of every tenant.
fn writers(per_tenant: usize) -> TenantWriters {
    TenantWriters::new(per_tenant, 100, WAIT)
}

#[track_caller]
fn assert_can_be_repeated(err: &DomainError) {
    let DomainError::ServiceUnavailable { retry_after, .. } = err else {
        panic!("expected ServiceUnavailable, got {err:?}");
    };
    assert_eq!(*retry_after, Some(WAIT));
}

#[tokio::test(start_paused = true)]
async fn a_writer_too_many_waits_and_then_fails() {
    let writers = writers(2);
    let first = writers.turn(TENANT).await.expect("a free turn");
    let _second = writers.turn(TENANT).await.expect("a free turn");
    let start = Instant::now();

    let err = writers.turn(TENANT).await.expect_err("no turn in time");

    assert_can_be_repeated(&err);
    assert_eq!(start.elapsed(), WAIT);
    drop(first);
    let _third = writers.turn(TENANT).await.expect("the first turn is over");
    assert_eq!(start.elapsed(), WAIT, "without another wait");
}

#[tokio::test(start_paused = true)]
async fn a_waiting_writer_gets_the_next_turn() {
    let writers = writers(1);
    let first = writers.turn(TENANT).await.expect("a free turn");

    let (second, ()) = tokio::join!(writers.turn(TENANT), async {
        tokio::time::sleep(WAIT / 2).await;
        drop(first);
    });

    assert!(second.is_ok(), "{second:?}");
}

#[tokio::test(start_paused = true)]
async fn the_writers_of_one_tenant_do_not_stop_another() {
    let writers = writers(1);
    let _busy = writers.turn(TENANT).await.expect("a free turn");
    let start = Instant::now();

    let _other = writers.turn(OTHER_TENANT).await.expect("a free turn");

    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The map must not grow with every tenant that ever had a writer.
#[tokio::test]
async fn a_tenant_without_a_writer_is_forgotten() {
    let writers = writers(1);
    let busy = writers.turn(TENANT).await.expect("a free turn");
    for _ in 0..100 {
        drop(writers.turn(Uuid::new_v4()).await.expect("a free turn"));
    }

    assert!(writers.tenants.lock().len() <= 2);
    assert!(writers.tenants.lock().contains_key(&TENANT));
    drop(busy);
}

/// A client that hangs up drops its request while it waits. The place in the
/// queue goes with it.
#[tokio::test(start_paused = true)]
async fn an_aborted_writer_leaves_its_place_in_the_queue() {
    let writers = Arc::new(writers(1));
    let first = writers.turn(TENANT).await.expect("a free turn");
    let waiting = tokio::spawn({
        let writers = Arc::clone(&writers);
        async move { writers.turn(TENANT).await.map(drop) }
    });
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished(), "it waits for its turn");
    waiting.abort();
    assert!(waiting.await.expect_err("aborted").is_cancelled());
    let start = Instant::now();

    drop(first);

    let _second = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

impl TenantWriters {
    /// Run a transaction whose body is `body` and whose COMMIT succeeds.
    async fn write<T: Send + 'static>(
        &self,
        body: impl Future<Output = Result<T, TxError>> + Send + 'static,
        after_commit: impl FnOnce(&T, CommitOutcome) + Send + 'static,
    ) -> Result<T, TxError> {
        let made = Made::default();
        let of_the_body = made.clone();
        let transaction = async move { of_the_body.by(body).await };
        self.run(TENANT, made, transaction, after_commit).await
    }
}

/// Starts to write, says so, and ends when it is told to.
fn work() -> (
    impl Future<Output = Result<(), TxError>> + Send + 'static,
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
) {
    let (entered, begun) = oneshot::channel();
    let (end, ended) = oneshot::channel::<()>();
    let work = async move {
        entered.send(()).expect("the test listens");
        ended.await.expect("the test ends the work");
        Ok(())
    };
    (work, begun, end)
}

/// A timeout or a client that hangs up drops the caller in the middle of its
/// change. The statement in the database goes on, and holds its connection. What
/// belongs to the change is done as well.
#[tokio::test(start_paused = true)]
async fn a_dropped_caller_keeps_its_turn_until_the_work_is_over() {
    let writers = Arc::new(writers(1));
    let (work, begun, end) = work();
    let (told, mut audit) = oneshot::channel();
    let caller = tokio::spawn({
        let writers = Arc::clone(&writers);
        let after_commit = move |(): &(), _| told.send(()).expect("the test listens");
        async move { writers.write(work, after_commit).await }
    });
    begun.await.expect("the work has begun");

    caller.abort();

    assert!(caller.await.expect_err("aborted").is_cancelled());
    let err = writers.turn(TENANT).await.expect_err("the work goes on");
    assert_can_be_repeated(&err);
    audit.try_recv().expect_err("nothing is committed yet");
    end.send(()).expect("nobody has dropped the work");
    let start = Instant::now();
    let _next = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
    audit.try_recv().expect("told before the turn was over");
}

#[tokio::test(start_paused = true)]
async fn the_caller_gets_the_result_and_the_turn_is_over() {
    let writers = writers(1);

    let told = Arc::new(Mutex::new(Vec::new()));
    let after_commit = || {
        let told = Arc::clone(&told);
        move |result: &i32, commit| told.lock().push((*result, commit))
    };

    let written = writers.write(async { Ok(42) }, after_commit()).await;
    let refused = async { Err(DomainError::TenantHasChildren.into()) };
    let refused = writers.write(refused, after_commit()).await;

    assert_eq!(written.expect("the result"), 42);
    assert_eq!(
        *told.lock(),
        [(42, CommitOutcome::Done)],
        "nothing about a change that was refused"
    );
    let refused = refused.expect_err("the error of the work");
    assert!(
        matches!(refused, TxError::Domain(DomainError::TenantHasChildren)),
        "{refused:?}"
    );
    let start = Instant::now();
    let _next = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The work never begins without a caller.
#[tokio::test(start_paused = true)]
async fn a_caller_that_goes_away_in_the_queue_changes_nothing() {
    let writers = Arc::new(writers(1));
    let first = writers.turn(TENANT).await.expect("a free turn");
    let (work, begun, _end) = work();
    let waiting = tokio::spawn({
        let writers = Arc::clone(&writers);
        async move { writers.write(work, |(), _| {}).await }
    });
    tokio::task::yield_now().await;

    waiting.abort();
    drop(first);

    begun.await.expect_err("the work was dropped");
}

#[tokio::test(start_paused = true)]
async fn a_panic_of_the_work_reaches_the_caller_and_ends_the_turn() {
    let writers = Arc::new(writers(1));
    let caller = tokio::spawn({
        let writers = Arc::clone(&writers);
        let work = async { panic!("the work is broken") };
        async move { writers.write(work, |(), _| {}).await }
    });

    let panic = caller.await.expect_err("a panic").into_panic();

    assert_eq!(panic.downcast_ref(), Some(&"the work is broken"));
    let start = Instant::now();
    let _next = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The request ID and the span.
type Seen = (Option<String>, Option<tracing::span::Id>);

/// The audit events of a deleted user are made inside the transaction, with the
/// id of the request. Its log lines belong to the span of the request.
#[tokio::test]
async fn the_work_knows_the_request_of_its_caller() {
    let writers = writers(1);
    let subscriber = tracing_subscriber::registry();
    let caller = async {
        let span = tracing::Span::current().id();
        let work = async {
            let request_id = toolkit::api::current_request_id();
            Ok((request_id, tracing::Span::current().id()))
        };
        let (tell, told) = oneshot::channel();
        let after_commit = |seen: &Seen, _| {
            let now = (
                toolkit::api::current_request_id(),
                tracing::Span::current().id(),
            );
            assert_eq!(now, *seen, "the same after the commit");
            tell.send(()).expect("the test listens");
        };
        let seen = writers.write(work, after_commit).await;
        told.await.expect("told");
        (span, seen)
    };
    let caller = toolkit::api::with_request_id(Some("req-42".to_owned()), caller);

    let (span, seen) = async { caller.instrument(tracing::info_span!("request")).await }
        .with_subscriber(subscriber)
        .await;

    assert!(span.is_some());
    let seen = seen.expect("the result");
    assert_eq!(seen, (Some("req-42".to_owned()), span));
}

// ---- A transaction without an answer ----------------------------------------
//
// Every test here in which AM writes a line listens to the log, also when it does not
// look at it. `cargo test` runs them in one process, and a line that is written for
// the first time while nobody listens can stay off for the others.

/// What `after_commit` was told.
type Told = Arc<Mutex<Vec<(i32, CommitOutcome)>>>;

/// Run a transaction that ends like this. `made` is what its body has made, or
/// `None` when the body has not come to its end.
async fn end(
    writers: &TenantWriters,
    made: Option<i32>,
    transaction: impl Future<Output = Result<(), TxError>> + Send + 'static,
) -> (Result<i32, TxError>, Vec<(i32, CommitOutcome)>) {
    let result = Made::default();
    if let Some(made) = made {
        result.put(made);
    }
    let told = Told::default();
    let after_commit = {
        let told = Arc::clone(&told);
        move |made: &i32, commit| told.lock().push((*made, commit))
    };
    let ended = writers.run(TENANT, result, transaction, after_commit).await;
    let told = told.lock().clone();
    (ended, told)
}

#[track_caller]
fn unfinished(ended: Result<i32, TxError>) -> (Option<UnfinishedChange>, String) {
    match ended {
        Err(TxError::Domain(err @ DomainError::ServiceUnavailable { .. })) => {
            (err.unfinished_change(), err.to_string())
        }
        other => panic!("expected ServiceUnavailable, got {other:?}"),
    }
}

/// The connection breaks after the COMMIT was sent. Nobody can say that nothing
/// was changed, and the audit line of the change would be lost for good.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_lost_answer_to_a_commit_is_told_as_such() {
    let writers = writers(1);
    let lost = async { Err(TxError::Db(connection_lost())) };

    let (ended, told) = end(&writers, Some(42), lost).await;

    let (why, text) = unfinished(ended);
    assert_eq!(why, Some(UnfinishedChange::OutcomeUnknown));
    for part in ["may have been made", "Read what is stored"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(told, [(42, CommitOutcome::Unknown)]);
    logs_assert(|lines| {
        let mut errors = lines.iter().filter(|line| line.contains("ERROR"));
        let (Some(line), None) = (errors.next(), errors.next()) else {
            return Err(format!("one error, got {lines:?}"));
        };
        contains_all(line, [&format!("tenant_id={TENANT}"), "failure=\"io\""])
    });
    assert!(!logs_contain("db.internal"), "the text of the driver");
    let _next = writers.turn(TENANT).await.expect("the turn is over");
}

/// Before the COMMIT, and when the database refuses it, nothing is left.
#[tokio::test(start_paused = true)]
async fn an_error_from_before_the_commit_changes_nothing() {
    let writers = writers(1);
    let lost = async { Err(TxError::Db(connection_lost())) };

    let (ended, told) = end(&writers, None, lost).await;

    assert!(matches!(ended, Err(TxError::Db(_))), "{ended:?}");
    assert_eq!(told, []);
}

/// `Made` forgets what an attempt has made when the database has refused its
/// COMMIT. The connection for the next attempt can be the one that breaks.
#[test]
fn only_a_missing_answer_leaves_the_outcome_open() {
    for (err, left) in [
        (TxError::Db(connection_lost()), Some(42)),
        (TxError::Db(refused("57P01", "shutting down")), Some(42)),
        (
            TxError::Db(refused("40001", "could not serialize access")),
            None,
        ),
        (TxError::Db(refused("23503", "still referenced")), None),
    ] {
        let made = Made::default();
        made.put(42);

        assert!(made.refused_by(&err).is_some(), "the error for the retry");

        assert_eq!(made.take(), left, "{err:?}");
    }
}

/// The host of the database is gone and nothing closes the connection. Without a
/// limit the tenant could write no more until a restart.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_write_without_an_end_gives_its_turn_back() {
    let writers = writers(1);
    let start = Instant::now();

    let (ended, told) = end(&writers, None, std::future::pending()).await;

    assert_eq!(start.elapsed(), LONGEST_WRITE);
    let (why, text) = unfinished(ended);
    assert_eq!(why, Some(UnfinishedChange::TimeIsUp));
    assert!(text.contains("nothing was changed"), "{text}");
    assert_eq!(told, []);
    let _next = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), LONGEST_WRITE, "without another wait");
}

#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_commit_without_an_end_is_not_known_either() {
    let writers = writers(1);
    let start = Instant::now();

    let (ended, told) = end(&writers, Some(42), std::future::pending()).await;

    assert_eq!(start.elapsed(), LONGEST_WRITE);
    let (why, _) = unfinished(ended);
    assert_eq!(why, Some(UnfinishedChange::OutcomeUnknown));
    assert_eq!(told, [(42, CommitOutcome::Unknown)]);
    let _next = writers.turn(TENANT).await.expect("a free turn");
}

/// The caller has its answer after the limit. The connection has not: nothing
/// ends a COMMIT that waits for a standby. If its place were free, the next
/// writers would take the connections that belong to the reads.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_place_is_taken_for_as_long_as_its_connection() {
    const LATE: Duration = Duration::from_secs(30);
    let writers = TenantWriters::new(2, 1, WAIT);
    let start = Instant::now();
    let commit = async {
        tokio::time::sleep(LONGEST_WRITE + LATE).await;
        Ok(())
    };

    let (ended, told) = end(&writers, Some(42), commit).await;

    assert_eq!(start.elapsed(), LONGEST_WRITE);
    assert_eq!(unfinished(ended).0, Some(UnfinishedChange::OutcomeUnknown));
    let refused = writers.turn(OTHER_TENANT).await.expect_err("no place");
    assert_can_be_repeated(&refused);
    assert_eq!(refused.unfinished_change(), None, "no tenant is to blame");
    tokio::time::sleep_until(start + LONGEST_WRITE + LATE).await;
    let _next = writers.turn(OTHER_TENANT).await.expect("a free place");
    assert_eq!(start.elapsed(), LONGEST_WRITE + LATE);
    assert_eq!(told, [(42, CommitOutcome::Unknown)], "told once");
}

/// The caller has its answer, and the log has its line. A stop could only wait in
/// vain, and warn about the change a second time.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_for_a_commit_that_was_given_up() {
    let writers = writers(1);
    let (ended, _) = end(&writers, Some(42), std::future::pending()).await;
    assert_eq!(unfinished(ended).0, Some(UnfinishedChange::OutcomeUnknown));

    assert!(writers.finish(Instant::now()).await, "nobody waits for it");
}

/// The line that nobody knows the outcome is not the last word, when the answer of
/// the database comes after all.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn the_late_answer_to_a_commit_is_in_the_log() {
    let answers = [
        (Ok(()), "the change was made"),
        (
            Err(TxError::Db(refused("40001", "could not serialize access"))),
            "nothing was changed",
        ),
        (Err(TxError::Db(connection_lost())), "nobody knows"),
    ];
    let writers = writers(1);
    for (answer, _) in &answers {
        let answer = match answer {
            Ok(()) => Ok(()),
            Err(TxError::Db(err)) => Err(TxError::Db(err.clone())),
            Err(TxError::Domain(err)) => panic!("no answer of a database: {err}"),
        };
        let late = async {
            tokio::time::sleep(LONGEST_WRITE + WAIT).await;
            answer
        };
        let (ended, _) = end(&writers, Some(42), late).await;
        assert_eq!(unfinished(ended).0, Some(UnfinishedChange::OutcomeUnknown));
    }
    tokio::time::sleep(WAIT * 2).await;

    logs_assert(|lines| {
        let late = lines
            .iter()
            .filter(|line| line.contains("without an answer in time"));
        let late: Vec<_> = late.collect();
        if late.len() != answers.len() {
            return Err(format!("one line for each answer, got {late:?}"));
        }
        let tenant = format!("tenant_id={TENANT}");
        for (line, (_, consequence)) in late.iter().zip(&answers) {
            contains_all(
                line,
                ["WARN", "am.db", &tenant, "after_secs=70", consequence],
            )?;
        }
        Ok(())
    });
}

/// The caller has heard that nothing was changed. So the write must not go on.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_write_that_was_given_up_makes_nothing_any_more() {
    let writers = writers(1);
    let made = Made::default();
    let (of_the_body, (committed, mut commit)) = (made.clone(), oneshot::channel());
    let transaction = async move {
        let body = async {
            tokio::time::sleep(LONGEST_WRITE + WAIT).await;
            Ok(42)
        };
        of_the_body.by(body).await?;
        committed.send(()).expect("the test listens");
        Ok(())
    };

    let ended = writers.run(TENANT, made, transaction, |_, _| {}).await;

    assert_eq!(unfinished(ended).0, Some(UnfinishedChange::TimeIsUp));
    assert!(writers.finish(Instant::now()).await, "it is over at once");
    commit.try_recv().expect_err("nothing was committed");
}

/// The body can come to its end in the poll in which its time is up.
#[tokio::test]
async fn what_a_body_makes_too_late_is_not_kept() {
    let made = Made::default();
    assert_eq!(made.give_up(), None);

    let late = made.by(async { Ok(42) }).await;

    let late = late.expect_err("the transaction is rolled back");
    assert_eq!(unfinished(Err(late)).0, Some(UnfinishedChange::TimeIsUp));
    assert_eq!(made.take(), None);
}

/// Contention would otherwise start the whole write again.
#[test]
fn a_write_that_was_given_up_is_not_repeated() {
    let made = Made::<i32>::default();
    let contention = TxError::Db(refused("40001", "could not serialize access"));
    assert!(made.refused_by(&contention).is_some());

    made.give_up();

    assert!(made.refused_by(&contention).is_none());
}

/// The server gives up a little before AM. Then the connection is free in time.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_statement_that_the_server_ended_is_told_as_a_change_without_an_end() {
    let writers = writers(1);
    let ended_by_the_server = async {
        tokio::time::sleep(longest_statement(LONGEST_WRITE)).await;
        Err(TxError::Db(refused("57014", "statement timeout")))
    };

    let (ended, told) = end(&writers, None, ended_by_the_server).await;

    let (why, text) = unfinished(ended);
    assert_eq!(why, Some(UnfinishedChange::TimeIsUp));
    assert!(text.contains("nothing was changed"), "{text}");
    assert_eq!(told, []);
    logs_assert(|lines| {
        let [line] = lines[..] else {
            return Err(format!("one line, got {lines:?}"));
        };
        let tenant = format!("tenant_id={TENANT}");
        contains_all(
            line,
            ["WARN", "am.db", "was given up", &tenant, "after_secs=54"],
        )
    });
    let _next = writers.turn(TENANT).await.expect("a free turn");
}

/// The lock of another change of the tenant would stop the next one too.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn the_end_of_the_wait_for_a_lock_names_the_tenant() {
    let writers = writers(1);
    let locked = async { Err(TxError::Db(refused("55P03", "lock timeout"))) };

    let (ended, _) = end(&writers, None, locked).await;

    let (why, _) = unfinished(ended);
    assert_eq!(why, Some(UnfinishedChange::TenantBusy));
    let _busy = writers.turn(TENANT).await.expect("a free turn");
    let late = writers.turn(TENANT).await.expect_err("no turn in time");
    assert_eq!(late.unfinished_change(), Some(UnfinishedChange::TenantBusy));
}

// ---- A write without its caller ----------------------------------------------

/// A write that ends with this error when its caller has gone.
async fn fail_unheard(err: TxError) {
    let writers = Arc::new(writers(1));
    let (entered, begun) = oneshot::channel();
    let (end, ended) = oneshot::channel::<()>();
    let work = async move {
        entered.send(()).expect("the test listens");
        ended.await.expect("the test ends the work");
        Err::<(), _>(err)
    };
    let caller = tokio::spawn({
        let writers = Arc::clone(&writers);
        async move { writers.write(work, |(), _| {}).await }
    });
    begun.await.expect("the work has begun");
    caller.abort();
    assert!(caller.await.expect_err("aborted").is_cancelled());

    end.send(()).expect("nobody has dropped the work");

    assert!(
        writers.finish(Instant::now() + WAIT).await,
        "the work is over"
    );
}

/// The only line, and it has all of this.
fn one_line(lines: &[&str], level: &str, reason: &str) -> Result<(), String> {
    let lines: Vec<_> = lines.iter().filter(|line| line.contains("am.db")).collect();
    let [line] = lines[..] else {
        return Err(format!("one line, got {lines:?}"));
    };
    let tenant = format!("tenant_id={TENANT}");
    contains_all(line, [level, &tenant, reason, "after its caller had gone"])
}

/// The service writes the audit line of a failure for its caller. Without one
/// this line is the only trace.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn an_error_that_nobody_receives_is_in_the_log() {
    fail_unheard(DomainError::internal("the row is broken").into()).await;

    logs_assert(|lines| one_line(lines, "ERROR", "the row is broken"));
}

#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_database_error_that_nobody_receives_has_one_line() {
    fail_unheard(TxError::Db(refused("42501", "no right to am.db.internal"))).await;

    logs_assert(|lines| one_line(lines, "ERROR", "database (code 42501)"));
    assert!(!logs_contain("no right"), "the text of the driver");
}

#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn an_outage_that_nobody_receives_is_a_warning() {
    fail_unheard(TxError::Db(connection_lost())).await;

    logs_assert(|lines| one_line(lines, "WARN", "error=\"io\""));
}

#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn an_error_that_the_caller_receives_is_not_in_the_log() {
    let writers = writers(1);
    let refused = async { Err::<(), _>(DomainError::TenantHasChildren.into()) };

    let refused = writers.write(refused, |(), _| {}).await;

    refused.expect_err("the caller hears it");
    assert!(!logs_contain("after its caller had gone"));
}

/// The process stops. The audit line of a change belongs to its task, so nobody
/// may end the runtime before it.
#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_the_writes_that_have_begun() {
    let writers = Arc::new(writers(1));
    let (work, begun, end) = work();
    let (told, mut audit) = oneshot::channel();
    let caller = tokio::spawn({
        let writers = Arc::clone(&writers);
        let after_commit = move |(): &(), _| told.send(()).expect("the test listens");
        async move { writers.write(work, after_commit).await }
    });
    begun.await.expect("the work has begun");
    caller.abort();
    let start = Instant::now();

    assert!(!writers.finish(Instant::now() + WAIT).await, "it goes on");
    assert_eq!(start.elapsed(), WAIT, "and the stop does not wait for ever");

    end.send(()).expect("nobody has dropped the work");
    assert!(writers.finish(Instant::now() + WAIT).await, "it is over");
    audit.try_recv().expect("with its audit line");
    assert_eq!(start.elapsed(), WAIT);
}

// ---- The limit for all tenants ---------------------------------------------

/// A quarter of the pool, and at least two connections, are for the reads, and
/// three for the audit outbox.
#[test]
fn a_part_of_the_pool_is_left_for_others() {
    for (connections, writers) in [
        (100, 72),
        (20, 12),
        (10, 4),
        (9, 3),
        (8, 3),
        (7, 2),
        (6, 1),
        // Too small for all of them.
        (5, 1),
        (2, 1),
        (1, 1),
        (0, 1),
    ] {
        assert_eq!(places(connections), writers, "{connections} connections");
    }
}

#[tokio::test(start_paused = true)]
async fn the_writers_of_many_tenants_share_the_places_of_the_pool() {
    let writers = TenantWriters::new(2, 3, WAIT);
    let mut busy = Vec::new();
    for tenant in 1..=3 {
        let turn = writers.turn(Uuid::from_u128(tenant)).await;
        busy.push(turn.expect("a free place"));
    }
    let start = Instant::now();

    let err = writers.turn(TENANT).await.expect_err("no place in time");

    assert_can_be_repeated(&err);
    assert_eq!(start.elapsed(), WAIT);
    busy.pop();
    let _next = writers.turn(TENANT).await.expect("a free place");
    assert_eq!(start.elapsed(), WAIT, "without another wait");
}

/// Both waits together take no longer than one alone.
#[tokio::test(start_paused = true)]
async fn the_wait_for_the_tenant_counts_for_the_place_too() {
    let writers = TenantWriters::new(1, 1, WAIT);
    let of_the_tenant = writers.turn(TENANT).await.expect("a free turn");
    let start = Instant::now();

    let (late, _still_busy) = tokio::join!(writers.turn(TENANT), async {
        // Queues for the place before the late writer does, and gets it.
        let other = writers.turn(OTHER_TENANT);
        let (other, ()) = tokio::join!(other, async {
            tokio::time::sleep(WAIT / 2).await;
            drop(of_the_tenant);
        });
        other.expect("the place that is free now")
    });

    assert_can_be_repeated(&late.expect_err("no place in time"));
    assert_eq!(start.elapsed(), WAIT);
}

/// A tenant with many writers must not take the places away from the others by
/// waiting on them.
#[tokio::test(start_paused = true)]
async fn whoever_waits_for_its_tenant_holds_no_place() {
    let writers = Arc::new(TenantWriters::new(1, 2, WAIT));
    let _busy = writers.turn(TENANT).await.expect("a free turn");
    let waiting: Vec<_> = (0..5)
        .map(|_| {
            let writers = Arc::clone(&writers);
            tokio::spawn(async move { writers.turn(TENANT).await.map(drop) })
        })
        .collect();
    tokio::task::yield_now().await;
    let start = Instant::now();

    let _other = writers.turn(OTHER_TENANT).await.expect("a free place");

    assert_eq!(start.elapsed(), Duration::ZERO);
    for task in waiting {
        assert!(!task.is_finished());
        task.abort();
    }
}

/// A client that hangs up while it waits for a place gives back its turn in the
/// tenant too.
#[tokio::test(start_paused = true)]
async fn an_aborted_wait_for_a_place_ends_the_turn_in_the_tenant() {
    let writers = Arc::new(TenantWriters::new(1, 1, WAIT));
    let busy = writers.turn(OTHER_TENANT).await.expect("a free place");
    let waiting = tokio::spawn({
        let writers = Arc::clone(&writers);
        async move { writers.turn(TENANT).await.map(drop) }
    });
    tokio::task::yield_now().await;
    waiting.abort();
    assert!(waiting.await.expect_err("aborted").is_cancelled());
    let start = Instant::now();

    drop(busy);

    let _next = writers.turn(TENANT).await.expect("a free turn and place");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

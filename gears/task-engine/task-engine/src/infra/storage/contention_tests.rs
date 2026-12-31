use sea_orm::{DbErr, RuntimeErr};
use toolkit_db::DbError;
use toolkit_db::secure::ScopeError;

use super::{is_contention, is_unreachable};
use crate::domain::error::DomainError;
use crate::domain::repos::StoreError;

fn failed(message: &str) -> DbErr {
    DbErr::Exec(RuntimeErr::Internal(message.to_owned()))
}

/// What each database says when it gives a transaction up for another one.
const GIVEN_UP: [&str; 4] = [
    "error returned from database: deadlock detected",
    "error returned from database: could not serialize access due to concurrent update",
    "error returned from database: 1213 (40001): Deadlock found when trying to get lock; \
     try restarting transaction",
    "error returned from database: (code: 5) database is locked",
];

#[test]
fn a_transaction_given_up_for_another_writer_is_told_from_a_failure() {
    for message in GIVEN_UP {
        assert!(is_contention(&failed(message)), "{message}");
        assert!(is_contention(&DbErr::Query(RuntimeErr::Internal(
            message.to_owned()
        ))));
    }
    // A broken statement, a broken rule and a lost connection are failures.
    for message in [
        "error returned from database: duplicate key value violates unique constraint \"pk\"",
        "error returned from database: relation \"te_tasks\" does not exist",
        "error communicating with database: connection reset by peer",
    ] {
        assert!(!is_contention(&failed(message)), "{message}");
    }
    assert!(!is_contention(&DbErr::RecordNotInserted));
}

#[test]
fn a_statement_that_met_another_writer_becomes_the_contention_error() {
    for message in GIVEN_UP {
        let store = StoreError::from(ScopeError::Db(failed(message)));
        assert!(matches!(store, StoreError::Contention), "{message}");
        assert_eq!(DomainError::from(store), DomainError::Contention);
    }
    // Every other error of a statement stays what it was.
    let broken = StoreError::from(ScopeError::Db(failed("syntax error at or near \"FORM\"")));
    assert!(matches!(broken, StoreError::Scope(_)));
    assert!(matches!(
        DomainError::from(broken),
        DomainError::Internal(_)
    ));
    let refused = StoreError::from(ScopeError::Denied("no tenant in scope"));
    assert!(matches!(refused, StoreError::Scope(_)));
}

#[test]
fn a_begin_or_commit_that_met_another_writer_becomes_the_contention_error() {
    for message in GIVEN_UP {
        assert_eq!(
            DomainError::from(DbError::Sea(failed(message))),
            DomainError::Contention,
            "{message}"
        );
    }
    assert!(matches!(
        DomainError::from(DbError::Sea(failed("connection closed"))),
        DomainError::Internal(_)
    ));
}

/// An error of the driver itself, as it reaches the engine from a
/// statement. Built from the driver's own type, so the texts the engine
/// knows it by are checked against the driver in use.
fn from_driver(error: sea_orm::SqlxError) -> DbErr {
    DbErr::Query(RuntimeErr::SqlxError(std::sync::Arc::new(error)))
}

/// What a database answers when it takes no statement now.
const NOT_SERVING: [&str; 10] = [
    "error returned from database: terminating connection because of crash of another server \
     process",
    "error returned from database: cannot execute INSERT in a read-only transaction",
    "error returned from database: 1290 (HY000): The MySQL server is running with the \
     --read-only option so it cannot execute this statement",
    "error returned from database: 1836 (HY000): Running in read-only mode",
    "error returned from database: terminating connection due to administrator command",
    "error returned from database: the database system is starting up",
    "error returned from database: the database system is shutting down",
    "error returned from database: sorry, too many clients already",
    "error returned from database: 1040 (08004): Too many connections",
    "error returned from database: 1053 (08S01): Server shutdown in progress",
];

#[test]
fn a_database_that_could_not_be_reached_is_told_from_a_failure() {
    use sea_orm::{ConnAcquireErr, SqlxError};

    // No connection was free in time, or the pool is closed.
    assert!(is_unreachable(&DbErr::ConnectionAcquire(
        ConnAcquireErr::Timeout
    )));
    assert!(is_unreachable(&DbErr::ConnectionAcquire(
        ConnAcquireErr::ConnectionClosed
    )));
    assert!(is_unreachable(&DbErr::Conn(RuntimeErr::Internal(
        "no route to host".to_owned()
    ))));
    // The connection was lost under a statement.
    let reset = || std::io::Error::from(std::io::ErrorKind::ConnectionReset);
    for lost in [
        SqlxError::Io(reset()),
        SqlxError::PoolTimedOut,
        SqlxError::PoolClosed,
        SqlxError::WorkerCrashed,
    ] {
        let text = lost.to_string();
        assert!(is_unreachable(&from_driver(lost)), "{text}");
    }
    let tls = SqlxError::Tls(Box::new(reset()));
    assert!(is_unreachable(&from_driver(tls)));
    // The database answered that it takes no statement now.
    for message in NOT_SERVING {
        assert!(is_unreachable(&failed(message)), "{message}");
    }

    // A statement the database refused, a row that is not there and a
    // transaction given up for another writer are something else.
    for message in [
        "error returned from database: duplicate key value violates unique constraint \"pk\"",
        "error returned from database: relation \"te_tasks\" does not exist",
        "error returned from database: canceling statement due to statement timeout",
        // A value a statement carried is not the answer of the database.
        "error returned from database: 1062 (23000): Duplicate entry \
         'sorry, too many clients already' for key 'te_dedup.PRIMARY'",
        "error returned from database: 10401 (HY000): something else",
        "error returned from database: duplicate key (cannot execute x in a read-only transaction)",
        "error returned from database: cannot execute INSERT in a read-write transaction",
        "syntax error: pool timed out while waiting for an open connection",
    ] {
        assert!(!is_unreachable(&failed(message)), "{message}");
    }
    assert!(!is_unreachable(&from_driver(SqlxError::RowNotFound)));
    assert!(!is_unreachable(&DbErr::RecordNotInserted));
    assert!(!is_unreachable(&DbErr::Custom(
        "pool timed out while waiting for an open connection".to_owned()
    )));
    for message in GIVEN_UP {
        assert!(!is_unreachable(&failed(message)), "{message}");
    }
    for message in NOT_SERVING {
        assert!(!is_contention(&failed(message)), "{message}");
    }
}

#[test]
fn a_database_that_could_not_be_reached_answers_come_again_and_not_a_failure() {
    use sea_orm::ConnAcquireErr;
    use task_engine_sdk::TaskEngineError;

    let timed_out = || DbErr::ConnectionAcquire(ConnAcquireErr::Timeout);

    // Under a statement.
    let store = StoreError::from(ScopeError::Db(timed_out()));
    assert!(matches!(store, StoreError::Unreachable), "{store:?}");
    let error = DomainError::from(store);
    assert_eq!(error, DomainError::DatabaseUnavailable);
    let sent = TaskEngineError::from(error);
    assert_eq!(sent.status_code(), 503);
    assert!(
        matches!(sent, TaskEngineError::ServiceUnavailable { .. }),
        "{sent:?}"
    );
    for message in NOT_SERVING {
        let store = StoreError::from(ScopeError::Db(failed(message)));
        assert!(matches!(store, StoreError::Unreachable), "{message}");
    }

    // At the start or the end of a transaction, and for a connection.
    assert_eq!(
        DomainError::from(DbError::Sea(timed_out())),
        DomainError::DatabaseUnavailable
    );
    assert_eq!(
        DomainError::from(DbError::Sea(from_driver(sea_orm::SqlxError::PoolClosed))),
        DomainError::DatabaseUnavailable
    );

    // A failure stays a failure, and says nothing of itself to the caller.
    let broken = DomainError::from(StoreError::from(ScopeError::Db(failed(
        "error returned from database: column \"nope\" does not exist",
    ))));
    assert!(matches!(broken, DomainError::Internal(_)), "{broken:?}");
    assert_eq!(TaskEngineError::from(broken).status_code(), 500);
    // A scope that allows nothing is no database that is down.
    let refused = StoreError::from(ScopeError::Denied("no tenant in scope"));
    assert!(matches!(refused, StoreError::Scope(_)));
}

#[test]
fn the_warning_of_an_unreachable_database_is_written_once_a_second() {
    // Whatever second the test starts in, forty calls in a row fall into
    // two seconds at most.
    let logged = (0..40).filter(|_| super::first_in_its_second()).count();
    assert!(logged <= 2, "{logged} of 40 calls logged");
}

#[test]
fn an_event_the_outbox_could_not_write_keeps_the_cause_of_the_database() {
    use event_broker_sdk::EventBrokerError;
    use toolkit_db::outbox::OutboxError;

    use crate::infra::publisher::PublishError;
    use crate::infra::storage::event_log::EventLogError;

    let through_the_outbox = |cause: DbErr| {
        let refused = EventBrokerError::from(OutboxError::Database(cause));
        StoreError::from(EventLogError::Publish(PublishError::Outbox(Box::new(
            refused,
        ))))
    };
    // The outbox writes in the transaction of the task: a deadlock on its
    // statement is tried again like one on any other statement.
    let met = through_the_outbox(failed(GIVEN_UP[0]));
    assert!(matches!(met, StoreError::Contention), "{met:?}");
    assert_eq!(DomainError::from(met), DomainError::Contention);
    // A lost connection tells the caller to come again.
    let lost = through_the_outbox(DbErr::Conn(RuntimeErr::Internal("gone".to_owned())));
    assert!(matches!(lost, StoreError::Unreachable), "{lost:?}");
    let answered = DomainError::from(lost);
    assert_eq!(
        task_engine_sdk::TaskEngineError::from(answered).status_code(),
        503
    );
    // A broken statement of the outbox, and an event it refused for a
    // reason of its own, are failures of the engine as before.
    let broken = through_the_outbox(failed("error returned from database: syntax error"));
    assert!(matches!(broken, StoreError::Failed(_)), "{broken:?}");
    let refused = EventBrokerError::Internal("a broken producer".to_owned());
    let own = StoreError::from(EventLogError::Publish(PublishError::Outbox(Box::new(
        refused,
    ))));
    assert!(matches!(own, StoreError::Failed(_)), "{own:?}");
    assert!(matches!(DomainError::from(own), DomainError::Internal(_)));
}

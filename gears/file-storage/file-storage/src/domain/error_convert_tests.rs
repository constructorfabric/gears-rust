use super::*;

#[test]
fn db_errors_convert_and_keep_source() {
    let e = DomainError::from(DbErr::Custom("boom".into()));
    assert!(matches!(&e, DomainError::Database { message, .. } if message.contains("boom")));

    for e in [
        e,
        DomainError::from(ScopeError::Db(DbErr::Custom("boom".into()))),
        DomainError::from(DbError::Sea(DbErr::Custom("boom".into()))),
    ] {
        assert!(e.retry_source().is_some());
    }
}

#[test]
fn other_errors_have_no_database_source() {
    let e = DomainError::from(ScopeError::Invalid("x"));
    assert!(matches!(e, DomainError::Database { .. }));
    assert!(e.retry_source().is_none());
    assert!(DomainError::database("x").retry_source().is_none());
    assert!(DomainError::InternalError.retry_source().is_none());
}

#[tokio::test]
async fn transaction_retries_only_typed_contention() -> Result<(), DomainError> {
    use std::sync::atomic::{AtomicU32, Ordering};

    use sea_orm::RuntimeErr;
    use toolkit_db::{ConnectOpts, DBProvider, TxConfig, connect_db};

    type RetryCase = (fn() -> DomainError, bool);
    const BUSY: &str = "error returned from database: (code: 5) database is locked";

    fn busy() -> DbErr {
        DbErr::Exec(RuntimeErr::Internal(BUSY.into()))
    }

    let db = connect_db("sqlite::memory:", ConnectOpts::default()).await?;
    let provider = DBProvider::<DomainError>::new(db);
    let cases: [RetryCase; 8] = [
        (|| DomainError::from(busy()), true),
        (|| DomainError::from(ScopeError::Db(busy())), true),
        (
            || DomainError::from(DbError::from(ScopeError::Db(busy()))),
            true,
        ),
        (
            || DomainError::from(DbError::from(ScopeError::Denied(BUSY))),
            false,
        ),
        (|| DomainError::from(DbError::Sea(busy())), true),
        (|| DomainError::database(BUSY), false),
        (|| DomainError::precondition_failed(BUSY), false),
        (
            || DomainError::from(DbErr::Custom("permanent failure".into())),
            false,
        ),
    ];

    for (make_error, should_retry) in cases {
        let attempts = AtomicU32::new(0);
        let result = provider
            .transaction(TxConfig::read_write().with_retry(), async |_tx| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(make_error())
                } else {
                    Ok(())
                }
            })
            .await;
        assert_eq!(result.is_ok(), should_retry, "{result:?}");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            if should_retry { 2 } else { 1 }
        );
    }
    Ok(())
}

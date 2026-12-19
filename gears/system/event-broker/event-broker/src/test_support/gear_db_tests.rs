//! The `SQLite` gear database file goes with its owner: once the harness, the
//! opened database or the migrated database is dropped, neither the file nor
//! its `-wal` and `-shm` companions is left in the temp dir. Unix only:
//! Windows refuses to remove a file a connection still holds open. The harness
//! database also opens in the immediate transaction mode the sample config
//! uses, so a read-then-write transaction waits for a held write lock.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sea_orm::{
    ColumnTrait, ConnectionTrait, Database, EntityTrait, QueryFilter, SqliteTransactionMode,
    TransactionOptions, TransactionTrait,
};
use sea_orm_migration::MigratorTrait;
use toolkit_db::secure::{AccessScope, SecureEntityExt, TxConfig, secure_insert};

use super::GearDb;
use crate::infra::storage::entity::spec_cache::{
    self, ActiveModel as SpecCacheAM, Column as SpecCacheColumn, Entity as SpecCacheEntity,
};
use crate::infra::storage::migrations::Migrator;
use crate::test_support::EventBrokerHarness;
use crate::test_support::module_boot::migrated_gear_db;

/// The database file a `SQLite` DSN (`sqlite://<path>?<params>`) names, with
/// its `-wal` and `-shm` companions.
fn database_files(dsn: &str) -> [PathBuf; 3] {
    let rest = dsn.strip_prefix("sqlite://").expect("a SQLite DSN");
    let path = Path::new(rest.split_once('?').map_or(rest, |(path, _)| path));
    let companion = |suffix: &str| {
        let mut name = OsString::from(path);
        name.push(suffix);
        PathBuf::from(name)
    };
    [path.to_owned(), companion("-wal"), companion("-shm")]
}

#[tokio::test]
async fn a_dropped_harness_leaves_no_database_file() {
    let harness = EventBrokerHarness::builder().build().await;
    let files = database_files(harness.dsn());
    // The migrations wrote through a pool that is still open, so the WAL and
    // its index exist beside the main file.
    assert_eq!(
        files.each_ref().map(|file| file.exists()),
        [true, true, true],
        "{files:?}"
    );

    drop(harness);

    assert_eq!(
        files.each_ref().map(|file| file.exists()),
        [false, false, false],
        "{files:?}"
    );
}

#[tokio::test]
async fn a_dropped_opened_database_leaves_no_file() {
    let opened = GearDb::Sqlite.open().await;
    let files = database_files(&opened.dsn);
    // Migrating writes through the pool, which stays open, so the WAL and its
    // index exist beside the main file.
    toolkit_db::migration_runner::run_migrations_for_testing(&opened.db, Migrator::migrations())
        .await
        .expect("migrations");
    assert_eq!(
        files.each_ref().map(|file| file.exists()),
        [true, true, true],
        "{files:?}"
    );

    drop(opened);

    assert_eq!(
        files.each_ref().map(|file| file.exists()),
        [false, false, false],
        "{files:?}"
    );
}

#[tokio::test]
async fn a_dropped_migrated_database_leaves_no_file() {
    let migrated = migrated_gear_db(&GearDb::Sqlite).await;
    let files = database_files(&migrated.dsn);
    // The migrations wrote through the pool it holds, which is still open, so
    // the WAL and its index exist beside the main file.
    assert_eq!(
        files.each_ref().map(|file| file.exists()),
        [true, true, true],
        "{files:?}"
    );

    drop(migrated);

    assert_eq!(
        files.each_ref().map(|file| file.exists()),
        [false, false, false],
        "{files:?}"
    );
}

/// A transaction that reads a row and then writes one waits for the write lock
/// another connection holds, instead of being refused with `database is
/// locked` at its first write. Twenty iterations in one run cover the timing
/// a single pass can miss.
#[tokio::test]
async fn a_read_then_write_transaction_waits_out_a_held_write_lock_on_the_harness_database() {
    const HOLDER_GTS_ID: &str = "gts.cf.core.events.topic.v1~x.eb.lock.topic.v1";
    const WRITER_GTS_ID: &str = "gts.cf.core.events.event.v1~x.eb.lock.written.v1~";
    const HOLD: Duration = Duration::from_millis(300);
    const BOUND: Duration = Duration::from_secs(5);

    for iteration in 0..20 {
        let migrated = GearDb::Sqlite.migrated().await;
        let db = migrated.db().db();

        let holder = Database::connect(&migrated.dsn)
            .await
            .expect("a raw connection to the harness database");
        let held = holder
            .begin_with_options(TransactionOptions {
                isolation_level: None,
                access_mode: None,
                sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            })
            .await
            .expect("the write lock is taken up front");
        let insert = format!(
            "INSERT INTO event_broker_spec_cache \
             (gts_id, kind, payload, topic, allowed_subject_types) \
             VALUES ('{HOLDER_GTS_ID}', 'topic', '{{}}', NULL, '[]')"
        );
        held.execute_unprepared(&insert)
            .await
            .expect("the holder writes a row under the lock");
        let release = tokio::spawn(async move {
            tokio::time::sleep(HOLD).await;
            held.commit().await.expect("the holder releases the lock");
        });

        let written: Result<(Option<spec_cache::Model>, spec_cache::Model), toolkit_db::DbError> =
            db.transaction_ref_mapped_with_config(TxConfig::default(), |tx| {
                Box::pin(async move {
                    let read = SpecCacheEntity::find()
                        .filter(SpecCacheColumn::GtsId.eq(HOLDER_GTS_ID))
                        .secure()
                        .scope_with(&AccessScope::allow_all())
                        .one(tx)
                        .await?;
                    let inserted = secure_insert::<SpecCacheEntity>(
                        SpecCacheAM {
                            id: sea_orm::ActiveValue::NotSet,
                            gts_id: sea_orm::Set(WRITER_GTS_ID.to_owned()),
                            kind: sea_orm::Set("event_type".to_owned()),
                            payload: sea_orm::Set("{}".to_owned()),
                            topic: sea_orm::Set(Some(HOLDER_GTS_ID.to_owned())),
                            allowed_subject_types: sea_orm::Set("[]".to_owned()),
                        },
                        &AccessScope::allow_all(),
                        tx,
                    )
                    .await?;
                    Ok((read, inserted))
                })
            })
            .await;

        tokio::time::timeout(BOUND, release)
            .await
            .expect("the holder task finishes within the bound")
            .expect("the holder task finishes");

        let (read, inserted) = written.expect("the read-then-write transaction waits out the lock");
        assert_eq!(
            read,
            Some(spec_cache::Model {
                id: 1,
                gts_id: HOLDER_GTS_ID.to_owned(),
                kind: "topic".to_owned(),
                payload: "{}".to_owned(),
                topic: None,
                allowed_subject_types: "[]".to_owned(),
            }),
            "iteration {iteration}"
        );
        assert_eq!(
            inserted,
            spec_cache::Model {
                id: 2,
                gts_id: WRITER_GTS_ID.to_owned(),
                kind: "event_type".to_owned(),
                payload: "{}".to_owned(),
                topic: Some(HOLDER_GTS_ID.to_owned()),
                allowed_subject_types: "[]".to_owned(),
            },
            "iteration {iteration}"
        );
    }
}

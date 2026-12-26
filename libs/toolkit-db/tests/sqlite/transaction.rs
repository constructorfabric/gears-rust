#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Transaction tests for the **secure** transaction API.
//!
//! Security contract:
//! - Tests must not use raw SQL execution from test code.
//! - All DB access happens via `Db` / `DbConn` / `DbTx` + secure wrappers.
//!
//! This test demonstrates the new secure transaction API that prevents
//! the factory-based bypass vulnerability.

use sea_orm::Set;
use sea_orm::entity::prelude::*;
use sea_orm_migration::prelude as mig;
use toolkit_db::TxConfig;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::{Db, SecureEntityExt, secure_insert};
use toolkit_db::{ConnectOpts, DBProvider, DbError, connect_db};
use toolkit_security::access_scope::{ScopeConstraint, ScopeFilter};
use toolkit_security::{AccessScope, pep_properties};
use uuid::Uuid;

mod ent {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq, DeriveEntityModel, toolkit_db::secure::Scopable)]
    #[sea_orm(table_name = "tx_test")]
    #[secure(
        tenant_col = "tenant_id",
        resource_col = "resource_id",
        no_owner,
        no_type
    )]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub tenant_id: Uuid,
        pub resource_id: Uuid,
        pub val: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

struct CreateTxTest;

impl mig::MigrationName for CreateTxTest {
    fn name(&self) -> &'static str {
        "m001_create_tx_test"
    }
}

#[async_trait::async_trait]
impl mig::MigrationTrait for CreateTxTest {
    async fn up(&self, manager: &mig::SchemaManager) -> Result<(), mig::DbErr> {
        manager
            .create_table(
                mig::Table::create()
                    .table(mig::Alias::new("tx_test"))
                    .if_not_exists()
                    .col(
                        mig::ColumnDef::new(mig::Alias::new("id"))
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(
                        mig::ColumnDef::new(mig::Alias::new("tenant_id"))
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        mig::ColumnDef::new(mig::Alias::new("resource_id"))
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        mig::ColumnDef::new(mig::Alias::new("val"))
                            .string()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &mig::SchemaManager) -> Result<(), mig::DbErr> {
        manager
            .drop_table(
                mig::Table::drop()
                    .table(mig::Alias::new("tx_test"))
                    .to_owned(),
            )
            .await
    }
}

async fn setup(db: Db) -> Db {
    run_migrations_for_testing(&db, vec![Box::new(CreateTxTest)])
        .await
        .expect("migrate");
    db
}

#[tokio::test]
async fn async_transactions_borrow_inputs_and_return_send_futures() {
    fn assert_send<T: Send>(_: &T) {}

    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let mut trace = Vec::new();
    let first = toolkit_db::Db::transaction(&db, TxConfig::read_write(), async |tx| {
        tokio::task::yield_now().await;
        assert_send(&tx);
        trace.push("db");
        Ok::<_, DbError>(trace.len())
    });
    assert_send(&first);
    assert_eq!(first.await.unwrap(), 1);
    let provider = DBProvider::<DbError>::new(db);
    let second = provider.transaction(TxConfig::read_only(), async |_tx| {
        tokio::task::yield_now().await;
        trace.push("provider");
        Err::<(), _>(DbError::InvalidConfig("body".into()))
    });
    assert_send(&second);
    assert!(matches!(second.await, Err(DbError::InvalidConfig(message)) if message == "body"));
    assert_eq!(trace, ["db", "provider"]);
    assert!(provider.conn().is_ok());
}

#[tokio::test]
async fn sqlite_with_tx_commit_persists_changes() {
    let opts = ConnectOpts {
        max_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db("sqlite:file:memdb_commit?mode=memory&cache=shared", opts)
        .await
        .expect("Failed to connect to database");
    let db = setup(db).await;

    let tenant_id = Uuid::new_v4();
    let scope = AccessScope::for_tenants(vec![tenant_id]);
    let resource_id = Uuid::new_v4();

    // The transaction borrows db so it remains usable after commit.
    let result = toolkit_db::Db::transaction(&db, TxConfig::read_write(), async |tx| {
        let am = ent::ActiveModel {
            tenant_id: Set(tenant_id),
            resource_id: Set(resource_id),
            val: Set("committed".to_owned()),
            ..Default::default()
        };
        let _ = secure_insert::<ent::Entity>(am, &scope, tx).await?;
        Ok::<(), anyhow::Error>(())
    })
    .await;
    result.expect("Transaction failed");

    // After transaction, use conn() to query
    let conn = db.conn().expect("conn");
    let count = ent::Entity::find()
        .secure()
        .scope_with(&scope)
        .count(&conn)
        .await
        .expect("count");
    assert_eq!(count, 1);
}

#[tokio::test]
async fn sqlite_with_tx_error_rolls_back() {
    let opts = ConnectOpts {
        max_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db("sqlite:file:memdb_rollback?mode=memory&cache=shared", opts)
        .await
        .expect("Failed to connect to database");
    let db = setup(db).await;

    let tenant_id = Uuid::new_v4();
    let scope = AccessScope::for_tenants(vec![tenant_id]);
    let resource_id = Uuid::new_v4();

    let res: anyhow::Result<()> =
        toolkit_db::Db::transaction(&db, TxConfig::read_write(), async |tx| {
            let am = ent::ActiveModel {
                tenant_id: Set(tenant_id),
                resource_id: Set(resource_id),
                val: Set("should_rollback".to_owned()),
                ..Default::default()
            };
            let _ = secure_insert::<ent::Entity>(am, &scope, tx).await?;
            anyhow::bail!("Simulated error");
        })
        .await;

    assert!(res.is_err());

    // Verify rollback: count should be 0
    let conn = db.conn().expect("conn");
    let count = ent::Entity::find()
        .secure()
        .scope_with(&scope)
        .count(&conn)
        .await
        .expect("count");
    assert_eq!(count, 0);
}

#[tokio::test]
async fn sqlite_with_tx_returns_value() {
    let opts = ConnectOpts {
        max_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db("sqlite:file:memdb_returns?mode=memory&cache=shared", opts)
        .await
        .expect("Failed to connect to database");
    let db = setup(db).await;

    let tenant_id = Uuid::new_v4();
    let scope = AccessScope::for_tenants(vec![tenant_id]);
    let resource_id = Uuid::new_v4();

    let inserted_id = toolkit_db::Db::transaction(&db, TxConfig::read_write(), async |tx| {
        let am = ent::ActiveModel {
            tenant_id: Set(tenant_id),
            resource_id: Set(resource_id),
            val: Set("test_value".to_owned()),
            ..Default::default()
        };
        let _ = secure_insert::<ent::Entity>(am, &scope, tx).await?;
        Ok::<Uuid, anyhow::Error>(resource_id)
    })
    .await;
    let inserted_id = inserted_id.expect("Transaction failed");

    assert_eq!(inserted_id, resource_id);

    let conn = db.conn().expect("conn");
    let found = ent::Entity::find()
        .secure()
        .scope_with(&AccessScope::single(ScopeConstraint::new(vec![
            ScopeFilter::in_uuids(pep_properties::OWNER_TENANT_ID, vec![tenant_id]),
            ScopeFilter::in_uuids(pep_properties::RESOURCE_ID, vec![resource_id]),
        ])))
        .one(&conn)
        .await
        .expect("select")
        .expect("row must exist");
    assert_eq!(found.val, "test_value");
}

/// Test: Task-local guard prevents `conn()` from being called inside a transaction.
///
/// Security: even if code uses another `Db` value inside a transaction closure,
/// calling `conn()` on it must fail. This prevents bypassing transaction isolation
/// by creating non-transactional runners inside a transaction.
#[tokio::test]
async fn sqlite_task_local_guard_prevents_conn_in_tx() {
    let opts = ConnectOpts {
        max_conns: Some(5), // Allow multiple connections
        ..Default::default()
    };
    let db = connect_db("sqlite:file:memdb_guard?mode=memory&cache=shared", opts)
        .await
        .expect("Failed to connect to database");

    // Clone a second `Db` value to attempt bypass inside the transaction.
    let db_for_tx = db.clone();

    let result: anyhow::Result<()> =
        toolkit_db::Db::transaction(&db, TxConfig::read_write(), async |_tx| {
            // Attempt to get a non-transactional connection - this MUST fail
            let err = db_for_tx
                .conn()
                .expect_err("conn() should fail inside transaction");

            // Verify it's the correct error type
            assert!(
                matches!(err, DbError::ConnRequestedInsideTx),
                "Expected ConnRequestedInsideTx, got: {err:?}"
            );

            Ok(())
        })
        .await;

    result.expect("Transaction body should complete");
}

/// Test: `conn()` succeeds outside of transactions.
///
/// Verifies that the task-local guard only blocks `conn()` inside transactions,
/// not outside of them.
#[tokio::test]
async fn sqlite_conn_succeeds_outside_transaction() {
    let opts = ConnectOpts {
        max_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db("sqlite:file:memdb_outside?mode=memory&cache=shared", opts)
        .await
        .expect("Failed to connect to database");

    // conn() should succeed outside of any transaction
    let conn = db.conn();
    assert!(conn.is_ok(), "conn() should succeed outside transaction");
}

#[tokio::test]
async fn read_only_rejects_mutations_but_allows_reads_and_a_later_writer() {
    use toolkit_db::secure::{
        ScopeError, SecureDeleteExt, SecureInsertExt, SecureInsertManyExt, SecureUpdateExt,
        secure_insert_many, secure_update_with_scope,
    };

    let db = setup(
        connect_db("sqlite::memory:", ConnectOpts::default())
            .await
            .unwrap(),
    )
    .await;
    let scope = AccessScope::allow_all();
    let row = || ent::ActiveModel {
        tenant_id: Set(Uuid::new_v4()),
        resource_id: Set(Uuid::new_v4()),
        val: Set("test".into()),
        ..Default::default()
    };
    let assert_read_only = |error| {
        assert!(
            matches!(error, ScopeError::ReadOnlyTransaction),
            "{error:?}"
        );
    };
    toolkit_db::Db::transaction(&db, TxConfig::read_only().with_retry(), async |tx| {
        assert_read_only(
            secure_insert::<ent::Entity>(row(), &scope, tx)
                .await
                .unwrap_err(),
        );
        assert_read_only(
            secure_insert_many::<ent::Entity>(vec![row()], &scope, tx)
                .await
                .unwrap_err(),
        );
        assert_read_only(
            secure_update_with_scope::<ent::Entity>(row(), &scope, Uuid::new_v4(), tx)
                .await
                .unwrap_err(),
        );
        let insert = || {
            ent::Entity::insert(row())
                .secure()
                .scope_unchecked(&scope)
                .unwrap()
        };
        assert_read_only(insert().exec(tx).await.unwrap_err());
        assert_read_only(insert().exec_with_returning(tx).await.unwrap_err());
        let many = ent::Entity::insert_many([row()])
            .secure()
            .scope_unchecked(&scope)
            .unwrap();
        assert_read_only(many.exec_with_returning(tx).await.unwrap_err());
        let update = || {
            ent::Entity::update_many()
                .col_expr(ent::Column::Val, sea_orm::sea_query::Expr::value("changed"))
                .secure()
                .scope_with(&scope)
        };
        assert_read_only(update().exec(tx).await.unwrap_err());
        assert_read_only(update().exec_with_returning(tx).await.unwrap_err());
        assert_read_only(
            ent::Entity::delete_many()
                .secure()
                .scope_with(&scope)
                .exec(tx)
                .await
                .unwrap_err(),
        );
        let count = ent::Entity::find()
            .secure()
            .scope_with(&scope)
            .count(tx)
            .await?;
        assert_eq!(count, 0);
        Ok::<(), DbError>(())
    })
    .await
    .unwrap();

    toolkit_db::Db::transaction(&db, TxConfig::read_write(), async |tx| {
        secure_insert::<ent::Entity>(row(), &scope, tx).await?;
        Ok::<(), DbError>(())
    })
    .await
    .unwrap();
    assert_eq!(
        ent::Entity::find()
            .secure()
            .scope_with(&scope)
            .count(&db.conn().unwrap())
            .await
            .unwrap(),
        1
    );
}

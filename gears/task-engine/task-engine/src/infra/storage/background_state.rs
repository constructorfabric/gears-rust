//! Reads and writes of `te_background_state`: the facts the background
//! work keeps between two processes and shares between the instances.
//!
//! The table has no tenant column: only the scope of the engine uses it.

use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, EntityTrait, QueryFilter, QuerySelect};
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, SecureEntityExt, SecureInsertExt, SecureUpdateExt};
use toolkit_security::AccessScope;

use super::entity::background_state::{ActiveModel, Column, Entity};
use crate::domain::repos::StoreError;

/// Name of the row that holds the end of the last daily cleanup.
pub const CLEANUP: &str = "cleanup";
/// Start of the names of the rows that hold where the check of the
/// counters of one kind stopped.
pub const RECONCILE_PREFIX: &str = "reconcile/";

/// Name no row has: the read of the database clock counts the rows of
/// this name, which is one look into the primary key.
const NO_ROW: &str = "clock";

/// The clock of the database, to the microsecond, as SQL of the backend
/// `db_engine` names. `None` on `SQLite`: its clock is the clock of the
/// machine, and every process that shares the file runs on that machine.
fn clock_sql(db_engine: &str) -> Option<&'static str> {
    match db_engine {
        "postgres" => Some("CURRENT_TIMESTAMP(6)"),
        // Not `CURRENT_TIMESTAMP`: that one is in the time zone of the
        // session.
        "mysql" => Some("UTC_TIMESTAMP(6)"),
        _ => None,
    }
}

/// What the clock of the database says now; `None` where the database
/// has no clock of its own (`SQLite`).
///
/// The statement is an aggregate over no row, so it answers with one row
/// whatever the table holds, and it reads no row of a task.
pub async fn database_now<C: DBRunner>(
    conn: &C,
    engine: &AccessScope,
    db_engine: &str,
) -> Result<Option<OffsetDateTime>, StoreError> {
    let Some(sql) = clock_sql(db_engine) else {
        return Ok(None);
    };
    let rows = Entity::find()
        .secure()
        .scope_with(engine)
        .filter(Condition::all().add(Column::Name.eq(NO_ROW)))
        .project_all(conn, |query| {
            query
                .select_only()
                .column_as(Expr::cust(sql), "now")
                .column_as(Column::Name.count(), "rows")
                .into_model::<super::ClockRow>()
        })
        .await?;
    Ok(rows.into_iter().next().map(|row| row.now))
}

/// The moment stored under `name`, if there is one.
pub async fn read<C: DBRunner>(
    conn: &C,
    engine: &AccessScope,
    name: &str,
) -> Result<Option<OffsetDateTime>, StoreError> {
    Ok(Entity::find()
        .secure()
        .scope_with(engine)
        .filter(Condition::all().add(Column::Name.eq(name)))
        .one(conn)
        .await?
        .map(|row| row.at))
}

/// The value stored under `name`: `None` when there is no row or the row
/// has no value.
pub async fn read_value<C: DBRunner>(
    conn: &C,
    engine: &AccessScope,
    name: &str,
) -> Result<Option<String>, StoreError> {
    Ok(Entity::find()
        .secure()
        .scope_with(engine)
        .filter(Condition::all().add(Column::Name.eq(name)))
        .one(conn)
        .await?
        .and_then(|row| row.value))
}

/// Stores `at` under `name`, whether the row exists or not. A value the
/// row has is kept.
pub async fn write<C: DBRunner>(
    conn: &C,
    engine: &AccessScope,
    name: &str,
    at: OffsetDateTime,
) -> Result<(), StoreError> {
    put(conn, engine, name, at, Value::Kept).await
}

/// Stores `at` and `value` under `name`, whether the row exists or not.
pub async fn write_value<C: DBRunner>(
    conn: &C,
    engine: &AccessScope,
    name: &str,
    at: OffsetDateTime,
    value: Option<String>,
) -> Result<(), StoreError> {
    put(conn, engine, name, at, Value::Set(value)).await
}

/// What a write does to the value of a row.
enum Value {
    /// The row keeps the value it has; a new row has none.
    Kept,
    /// The row gets this value, or none.
    Set(Option<String>),
}

async fn put<C: DBRunner>(
    conn: &C,
    engine: &AccessScope,
    name: &str,
    at: OffsetDateTime,
    value: Value,
) -> Result<(), StoreError> {
    let mut update = Entity::update_many().col_expr(Column::At, Expr::value(at));
    if let Value::Set(value) = &value {
        update = update.col_expr(Column::Value, Expr::value(value.clone()));
    }
    let changed = update
        .filter(Condition::all().add(Column::Name.eq(name)))
        .secure()
        .scope_with(engine)
        .exec(conn)
        .await?;
    if changed.rows_affected > 0 {
        return Ok(());
    }
    let row = ActiveModel {
        name: Set(name.to_owned()),
        at: Set(at),
        value: Set(match value {
            Value::Kept => None,
            Value::Set(value) => value,
        }),
    };
    // Another writer may insert the row first: then its moment stands,
    // and it is as fresh as this one.
    let inserted = Entity::insert(row.clone())
        .secure()
        .scope_with_model(engine, &row)?
        .on_conflict_raw(
            OnConflict::column(Column::Name)
                .do_nothing_on([Column::Name])
                .to_owned(),
        )
        .exec(conn)
        .await;
    match inserted {
        Ok(_) | Err(toolkit_db::secure::ScopeError::Db(sea_orm::DbErr::RecordNotInserted)) => {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

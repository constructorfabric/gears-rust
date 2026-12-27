//! The clock of the database, as an expression for a statement and as a value for a
//! transaction. Replicas with different clocks agree on it.

use std::time::Duration;

use sea_orm::sea_query::{Expr, ExprTrait, Func, SimpleExpr};
use sea_orm::{ColumnTrait, DbBackend, EntityTrait, FromQueryResult, QuerySelect};
use time::OffsetDateTime;
use toolkit_db::secure::{DbTx, SecureEntityExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::helpers::{TxError, id_eq, map_scope_to_tx};
use crate::domain::error::DomainError;
use crate::infra::storage::entity::tenants;

/// `julianday` counts days.
const SECONDS_OF_A_DAY: f64 = 86_400.0;

#[derive(FromQueryResult)]
struct DatabaseTime {
    now: OffsetDateTime,
}

/// The time of the database at this statement, and not at the start of the
/// transaction, which can have waited for its turn since. The row of the tenant
/// is read only to have something to select from.
pub(super) async fn database_time(
    tx: &DbTx<'_>,
    backend: DbBackend,
    tenant_id: Uuid,
) -> Result<OffsetDateTime, TxError> {
    let now = database_now(backend);
    let rows = tenants::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .filter(id_eq(tenant_id))
        .project_all(tx, |tenant| {
            tenant
                .select_only()
                .column_as(now, "now")
                .into_model::<DatabaseTime>()
        })
        .await
        .map_err(map_scope_to_tx)?;
    let time = rows
        .first()
        .ok_or_else(|| DomainError::internal(format!("tenant {tenant_id} has no row")))?;
    Ok(time.now)
}

/// The time of the database for one statement, see [`database_time`].
pub(super) fn database_now(backend: DbBackend) -> SimpleExpr {
    match backend {
        DbBackend::Sqlite => {
            let rfc3339 = ["%Y-%m-%dT%H:%M:%fZ", "now"].map(constant);
            Func::cust("strftime").args(rfc3339).into()
        }
        _ => Func::cust("clock_timestamp").into(),
    }
}

/// A value in the text of the statement and not among its parameters.
fn constant(value: impl Into<sea_orm::Value>) -> SimpleExpr {
    Expr::Constant(value.into())
}

/// The column in a form that can be compared. `SQLite` keeps times as text, and
/// the default of a column writes them in another form than AM.
pub(super) fn instant(backend: DbBackend, column: impl ColumnTrait) -> SimpleExpr {
    match backend {
        DbBackend::Sqlite => Func::cust("julianday").arg(Expr::col(column)).into(),
        _ => Expr::col(column),
    }
}

/// Whether the time in `column` is at least `age` ago, by the clock of the
/// database at this statement. Postgres can look for it in an index, because the
/// start of the statement is one value for all rows. `clock_timestamp()` is not.
pub(super) fn is_older(backend: DbBackend, column: impl ColumnTrait, age: Duration) -> SimpleExpr {
    let age = age.as_secs_f64();
    let latest = if backend == DbBackend::Sqlite {
        let now = Func::cust("julianday").arg(constant("now"));
        Expr::expr(now).sub(age / SECONDS_OF_A_DAY)
    } else {
        // Years, months, weeks, days, hours, minutes and seconds.
        let age = Func::cust("make_interval")
            .args([0; 6].map(constant))
            .arg(age);
        Expr::expr(Func::cust("statement_timestamp")).sub(age)
    };
    instant(backend, column).lte(latest)
}

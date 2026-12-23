//! Free-text search over a unit's snapshot, for the gears whose approval units the approvals inbox
//! searches with its `q` (approvals AP-D-12).
//!
//! A unit matches when the text occurs, case-insensitively, in a string value of its snapshot, at
//! any depth. Object keys, numbers, booleans and nulls are not searched: a search for `price` must
//! not keep every unit whose snapshot merely has a `price` key. The text is matched literally:
//! `%`, `_` and `\` are escaped, so none of them is a `LIKE` wildcard.
//!
//! The condition is one `EXISTS` over the snapshot's own values, inside the statement the caller
//! builds, so it narrows a page and a grouped count alike and the scoped select around it keeps its
//! tenant scope.

use sea_orm::sea_query::{Alias, BinOper, Expr, ExprTrait, Func, Query};
use sea_orm::{Condition, DbBackend};
use toolkit_db::odata::sea_orm_filter::escape_like;

/// The collation the BSS gears fold text case through on Postgres: ICU's root locale, which folds
/// Unicode whatever the database's own locale is (a `C` database's `lower()` folds ASCII only).
/// This search, pricing's book search and products' SKU search all fold through it, so a
/// deployment's Postgres is built with ICU for them; they name this one constant.
pub const PG_FOLD_COLLATION: &str = "und-x-icu";

/// The JSON path whose items are every value of the snapshot at any depth, the snapshot itself
/// included. Lax mode may yield an item twice (an array is also unwrapped); the `EXISTS` does not
/// count, so a repeat changes nothing.
const EVERY_VALUE: &str = "lax $.**";

/// The alias of the table-valued source the condition reads the snapshot's values from.
const VALUES: &str = "snapshot_value";

/// The units whose `snapshot` has a string value that contains `text`, case-insensitively.
///
/// `snapshot` is the unit's snapshot column as an expression of the select this condition
/// narrows, for example `Expr::col((approval_unit::Entity, approval_unit::Column::Snapshot))`.
/// `text` is the caller's text as it is; this function escapes it. An empty `text` keeps every
/// unit that has at least one string value.
///
/// On Postgres the snapshot is `jsonb` and its values are read with `jsonb_path_query`; both
/// sides are lower-cased under [`PG_FOLD_COLLATION`], which is Unicode lower-casing rather than
/// full case folding (`ß` does not match `SS`). On `SQLite` the snapshot is JSON text and its
/// values are read with `json_tree`; both sides fold through `SQLite`'s `lower()`, which folds
/// ASCII only.
///
/// # Raw SQL: a narrow exception to TOOLKIT-DB-002
///
/// TOOLKIT-DB-002 (`docs/toolkit-pr-review/rules/toolkit.md`) keeps raw SQL to migrations. The
/// condition is built with sea-query: the `EXISTS` subquery, the table-valued function as its
/// source (`from_function`), the type test, `LIKE` and its `ESCAPE` (`BinOper::Escape`). The
/// Postgres fold's fragments that have no builder spelling in the pinned sea-query are
/// hand-written, as recorded in approvals AP-D-12: `COLLATE` on an expression, and `#>> '{}'`,
/// which reads a JSON string value as its text. What keeps them safe:
///
/// - only constants of this module ([`PG_FOLD_COLLATION`]) are formatted into the SQL text;
/// - every value is bound: the snapshot is the caller's own column expression, and the JSON path
///   and the pattern are bound parameters;
/// - `LIKE`'s metacharacters in `text` are escaped (`escape_like`), so the pattern is literal.
///
/// The condition is added to the caller's scoped select, so the tenant scope around it holds.
#[must_use]
pub fn snapshot_contains(backend: DbBackend, snapshot: Expr, text: &str) -> Condition {
    let pattern = Expr::val(format!("%{}%", escape_like(text)));
    let mut values = Query::select();
    values.expr(Expr::val(1));
    if backend == DbBackend::Postgres {
        // A scalar-valued function's one column is named by its alias.
        let value = Expr::col(Alias::new(VALUES));
        values
            .from_function(
                Func::cust("jsonb_path_query")
                    .arg(snapshot)
                    .arg(Expr::val(EVERY_VALUE).cast_as("jsonpath")),
                Alias::new(VALUES),
            )
            .and_where(Expr::expr(Func::cust("jsonb_typeof").arg(value.clone())).eq("string"))
            .and_where(literal_like(
                pg_folded(Expr::cust_with_expr("($1 #>> '{}')", value)),
                pg_folded(pattern.cast_as("text")),
            ));
    } else {
        let column = |name: &str| Expr::col((Alias::new(VALUES), Alias::new(name)));
        values
            .from_function(Func::cust("json_tree").arg(snapshot), Alias::new(VALUES))
            .and_where(column("type").eq("text"))
            .and_where(literal_like(
                Expr::expr(Func::lower(column("value"))),
                Expr::expr(Func::lower(pattern)),
            ));
    }
    Condition::all().add(Expr::exists(values.take()))
}

/// `value LIKE pattern ESCAPE '\'`: the pattern's `\` escapes its `%` and `_` ([`escape_like`]).
fn literal_like(value: Expr, pattern: Expr) -> Expr {
    value.binary(
        BinOper::Like,
        pattern.binary(
            BinOper::Escape,
            Expr::Constant(sea_orm::Value::Char(Some('\\'))),
        ),
    )
}

/// `lower(expr COLLATE "und-x-icu")`: Postgres' Unicode lower-casing under [`PG_FOLD_COLLATION`].
/// Hand-written: sea-query has no `COLLATE` on an expression (see [`snapshot_contains`]).
fn pg_folded(expr: Expr) -> Expr {
    Expr::cust_with_expr(format!(r#"lower($1 COLLATE "{PG_FOLD_COLLATION}")"#), expr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::sea_query::{PostgresQueryBuilder, SqliteQueryBuilder};

    /// The condition as each backend's SQL, narrowing a select of `unit`'s `snapshot`.
    fn sql(backend: DbBackend, text: &str) -> String {
        let condition = snapshot_contains(
            backend,
            Expr::col((Alias::new("unit"), Alias::new("snapshot"))),
            text,
        );
        let mut select = Query::select();
        select
            .expr(Expr::val(1))
            .from(Alias::new("unit"))
            .cond_where(condition);
        if backend == DbBackend::Postgres {
            select.to_string(PostgresQueryBuilder)
        } else {
            select.to_string(SqliteQueryBuilder)
        }
    }

    #[test]
    fn postgres_reads_every_string_value_folded_through_icu() {
        assert_eq!(
            sql(DbBackend::Postgres, "50%_Off"),
            r#"SELECT 1 FROM "unit" WHERE EXISTS(SELECT 1 FROM jsonb_path_query("unit"."snapshot", CAST('lax $.**' AS jsonpath)) AS "snapshot_value" WHERE jsonb_typeof("snapshot_value") = 'string' AND (lower(("snapshot_value" #>> '{}') COLLATE "und-x-icu")) LIKE (lower(CAST(E'%50\\%\\_Off%' AS text) COLLATE "und-x-icu")) ESCAPE E'\\')"#
        );
    }

    #[test]
    fn sqlite_reads_every_text_value_folded_by_lower() {
        assert_eq!(
            sql(DbBackend::Sqlite, "50%_Off"),
            r#"SELECT 1 FROM "unit" WHERE EXISTS(SELECT 1 FROM json_tree("unit"."snapshot") AS "snapshot_value" WHERE "snapshot_value"."type" = 'text' AND LOWER("snapshot_value"."value") LIKE LOWER('%50\%\_Off%') ESCAPE '\')"#
        );
    }
}

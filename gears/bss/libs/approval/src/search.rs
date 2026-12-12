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

use sea_orm::sea_query::Expr;
use sea_orm::{Condition, DbBackend};
use toolkit_db::odata::sea_orm_filter::escape_like;

/// The collation the text folds case through on Postgres: ICU's root locale, which folds Unicode
/// whatever the database's own locale is (a `C` database's `lower()` folds ASCII only). The BSS
/// gears' other text searches fold through the same collation, so a deployment's Postgres is
/// already built with ICU for them.
pub const PG_FOLD_COLLATION: &str = "und-x-icu";

/// The JSON path whose items are every value of the snapshot at any depth, the snapshot itself
/// included. Lax mode may yield an item twice (an array is also unwrapped); the `EXISTS` does not
/// count, so a repeat changes nothing.
const EVERY_VALUE: &str = "lax $.**";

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
/// # Raw SQL: a deliberate exception to TOOLKIT-DB-002
///
/// TOOLKIT-DB-002 (`docs/toolkit-pr-review/rules/toolkit.md`) keeps raw SQL to migrations. This
/// condition is hand-written SQL on purpose, recorded in approvals AP-D-12: sea-query has no way
/// to spell `jsonb_path_query` or `json_tree` as a table-valued source, nor `COLLATE` on an
/// expression, nor `LIKE ... ESCAPE`. What keeps it safe:
///
/// - only constants of this module ([`PG_FOLD_COLLATION`]) are formatted into the SQL text;
/// - every value is bound: the snapshot is the caller's own column expression, and the JSON path
///   and the pattern are bound parameters;
/// - `LIKE`'s metacharacters in `text` are escaped (`escape_like`), so the pattern is literal.
///
/// The condition is added to the caller's scoped select, so the tenant scope around it holds.
#[must_use]
pub fn snapshot_contains(backend: DbBackend, snapshot: Expr, text: &str) -> Condition {
    let pattern = format!("%{}%", escape_like(text));
    let expr = if backend == DbBackend::Postgres {
        Expr::cust_with_exprs(
            format!(
                r#"EXISTS (SELECT 1 FROM jsonb_path_query($1, CAST($2 AS jsonpath)) AS snapshot_value(v) WHERE jsonb_typeof(snapshot_value.v) = 'string' AND lower((snapshot_value.v #>> '{{}}') COLLATE "{PG_FOLD_COLLATION}") LIKE lower(CAST($3 AS text) COLLATE "{PG_FOLD_COLLATION}") ESCAPE '\')"#
            ),
            [snapshot, Expr::val(EVERY_VALUE), Expr::val(pattern)],
        )
    } else {
        Expr::cust_with_exprs(
            r"EXISTS (SELECT 1 FROM json_tree(?) AS snapshot_value WHERE snapshot_value.type = 'text' AND lower(snapshot_value.value) LIKE lower(?) ESCAPE '\')",
            [snapshot, Expr::val(pattern)],
        )
    };
    Condition::all().add(expr)
}

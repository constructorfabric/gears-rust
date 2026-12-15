//! Injection-safe filter translation: a validated `FilterNode<F>` becomes a
//! parameterized `ClickHouse` `WHERE` fragment plus an ordered bind list.
//!
//! Identifiers come only from the closed allowlists ([`record_column`] /
//! [`usage_type_column`]); values are always bound via `?` placeholders via
//! [`crate::infra::storage::query::bind::odata_value_to_bind`].
//!
//! ## `ClickHouse` vs `PostgreSQL` dialect differences
//!
//! - Placeholders: `ClickHouse` uses positional `?` (not `$N`); there is no
//!   numbered parameter index in the query fragment — the bind order is tracked
//!   by `SqlCtx::binds` alone.
//! - Metadata push-down: `metadata['key']` (map subscript) replaces `metadata
//!   ->> $key`.
//! - `DateTime64(6)` comparisons use `i64` epoch-microseconds bound as
//!   `DateTime64Micros` and converted by `fromUnixTimestamp64Micro(?)`.
//! - String comparisons for `status` / `kind` are straightforward (`String`
//!   bind).
//! - A one-element `IN` list is emitted as `column = ?`, not `column IN (?)`.
//!   The two are equivalent, but `ClickHouse` only treats a sorting-key prefix
//!   column as *fixed* — which is what lets `list` read in key order and stop
//!   at its `LIMIT` instead of sorting the whole tenant, and what switches key
//!   pruning from generic exclusion search to binary search — when the
//!   predicate is an equality. The gateway's authorization scope arrives as
//!   `tenant_id in (<one tenant>)` on every request, so this is the hot path,
//!   measured at ~11x fewer rows read on a paged list.
//! - The `OData` string functions (`startswith` / `endswith` / `contains`)
//!   become `startsWith(col, ?)` / `endsWith(col, ?)` / `position(col, ?) > 0`
//!   on a `String` column — plain substring tests, so a `%` or `_` in the
//!   value needs no `LIKE` escaping, and case-sensitive as `OData` specifies.
//!   On a `Nullable(String)` column (`subject_id`, `subject_type`) they yield
//!   `NULL` for an absent value, which excludes the row — the same as `<>`.
//!   `ClickHouse` refuses an `Enum8` argument to these functions, so on
//!   `status` / `kind` the function is instead evaluated here over the
//!   column's closed value set and emitted as the `=` / `IN` predicate the
//!   column already serves (see [`enum_values`]).

use toolkit_odata::filter::{FilterField, FilterNode, FilterOp};

pub use super::bind::{SqlBind, bind_one, odata_value_to_bind};
pub use toolkit_odata::filter::ODataValue;

/// Closed allowlist mapping a `usage_records` filter-field name to its column.
///
/// The identity map is the security boundary — only these nine identifiers can
/// ever reach the SQL string. `gts_id` is intentionally absent: it is a typed
/// parameter on the SPI, not a `$filter` field.
#[must_use]
pub fn record_column(field_name: &str) -> Option<&'static str> {
    match field_name {
        "id" => Some("id"),
        "created_at" => Some("created_at"),
        "tenant_id" => Some("tenant_id"),
        "resource_id" => Some("resource_id"),
        "resource_type" => Some("resource_type"),
        "subject_id" => Some("subject_id"),
        "subject_type" => Some("subject_type"),
        "corrects_id" => Some("corrects_id"),
        "status" => Some("status"),
        _ => None,
    }
}

/// Closed allowlist mapping a `usage_type_catalog` filter-field name to its column.
#[must_use]
pub fn usage_type_column(field_name: &str) -> Option<&'static str> {
    match field_name {
        "gts_id" => Some("gts_id"),
        "kind" => Some("kind"),
        _ => None,
    }
}

/// Values of the `usage_records.status` column, in `Enum8` declaration order.
///
/// Must match [`crate::infra::storage::migrator::m0001_init::STATUS_COLUMN_TYPE`];
/// a test pins the two together.
pub(crate) const STATUS_VALUES: &[&str] = &["active", "inactive"];

/// Values of the `usage_type_catalog.kind` column, in `Enum8` declaration order.
///
/// Must match [`crate::infra::storage::migrator::m0001_init::KIND_COLUMN_TYPE`];
/// a test pins the two together.
pub(crate) const KIND_VALUES: &[&str] = &["counter", "gauge"];

/// The closed value set of an `Enum8` column, or `None` for a `String` one.
///
/// A text function on an enum column is resolved against this set at
/// translation time rather than sent to `ClickHouse`, which rejects
/// `startsWith` / `endsWith` / `position` over an `Enum8`
/// (`ILLEGAL_TYPE_OF_ARGUMENT`). Keyed by column, so both allowlists share it.
fn enum_values(column: &str) -> Option<&'static [&'static str]> {
    match column {
        "status" => Some(STATUS_VALUES),
        "kind" => Some(KIND_VALUES),
        _ => None,
    }
}

/// The `OData` string functions a `$filter` can apply to a `String` field.
#[derive(Debug, Clone, Copy)]
enum TextFn {
    /// `contains(field, 'needle')`.
    Contains,
    /// `startswith(field, 'needle')`.
    StartsWith,
    /// `endswith(field, 'needle')`.
    EndsWith,
}

impl TextFn {
    /// The function `op` stands for, or `None` for any other operator.
    fn from_op(op: FilterOp) -> Option<Self> {
        match op {
            FilterOp::Contains => Some(Self::Contains),
            FilterOp::StartsWith => Some(Self::StartsWith),
            FilterOp::EndsWith => Some(Self::EndsWith),
            _ => None,
        }
    }

    /// The function evaluated in Rust, with the same semantics the SQL form
    /// has: case-sensitive, and an empty `needle` matches everything.
    fn matches(self, haystack: &str, needle: &str) -> bool {
        match self {
            Self::Contains => haystack.contains(needle),
            Self::StartsWith => haystack.starts_with(needle),
            Self::EndsWith => haystack.ends_with(needle),
        }
    }

    /// The predicate over a `String` column, with the needle as a `?` bind.
    fn sql(self, column: &str) -> String {
        match self {
            Self::Contains => format!("position({column}, ?) > 0"),
            Self::StartsWith => format!("startsWith({column}, ?)"),
            Self::EndsWith => format!("endsWith({column}, ?)"),
        }
    }
}

/// Translate a text function on `column`, pushing its binds onto `ctx`.
///
/// On a `String` column the needle is bound and the `ClickHouse` function
/// emitted. On an `Enum8` column ([`enum_values`]) the function is evaluated
/// over the value set here and the matches are emitted as the equality / `IN`
/// the column already serves: no match is the constant `0` (false), one match
/// `column = ?`, several `column IN (?, …)`. Each matched value is bound, so the
/// emitted text never carries a value, caller-supplied or not.
fn translate_text_function(
    column: &str,
    op: FilterOp,
    text_fn: TextFn,
    value: &ODataValue,
    ctx: &mut SqlCtx,
) -> Result<String, String> {
    let ODataValue::String(needle) = value else {
        return Err(format!("`{op}` requires a string value"));
    };

    let Some(values) = enum_values(column) else {
        ctx.push(SqlBind::Str(needle.clone()));
        return Ok(text_fn.sql(column));
    };

    let matched: Vec<&str> = values
        .iter()
        .copied()
        .filter(|candidate| text_fn.matches(candidate, needle))
        .collect();
    for candidate in &matched {
        ctx.push(SqlBind::Str((*candidate).to_owned()));
    }
    Ok(match matched.len() {
        0 => "0".to_owned(),
        1 => format!("{column} = ?"),
        n => format!("{column} IN ({})", vec!["?"; n].join(", ")),
    })
}

/// Bind accumulator for a single `ClickHouse` SQL statement.
///
/// `ClickHouse` uses positional `?` placeholders — there is no `$N` index.
/// `binds` holds the values in the order they must be applied via `bind_one`,
/// matching the left-to-right `?` occurrence in the assembled query.
///
/// Callers that need to precede the filter binds with fixed binds (e.g. a
/// `gts_id` bound as the first `?`) should push those first, then pass `ctx`
/// to the translate functions.
pub struct SqlCtx {
    /// Accumulated binds in placeholder order.
    ///
    /// `pub(crate)` so the stores and keyset helper can accumulate binds in the
    /// same ordered context; not exposed to external consumers.
    pub(crate) binds: Vec<SqlBind>,
}

impl SqlCtx {
    /// Create an empty context.
    #[must_use]
    pub fn new() -> Self {
        Self { binds: Vec::new() }
    }

    /// Append a bind. Called by translate functions for every `?` emitted.
    pub(crate) fn push(&mut self, b: SqlBind) {
        self.binds.push(b);
    }
}

impl Default for SqlCtx {
    fn default() -> Self {
        Self::new()
    }
}

/// Map a comparison [`FilterOp`] to its SQL operator string.
///
/// # Errors
///
/// Returns an error string for any other operator: `In` / `And` / `Or` are
/// handled structurally by the translators (they never arrive in a `Binary`
/// node), and the string functions (`Contains` / `StartsWith` / `EndsWith`)
/// are translated by [`translate_text_function`] before this is consulted.
fn op_sql(op: FilterOp) -> Result<&'static str, String> {
    match op {
        FilterOp::Eq => Ok("="),
        FilterOp::Ne => Ok("<>"),
        FilterOp::Gt => Ok(">"),
        FilterOp::Ge => Ok(">="),
        FilterOp::Lt => Ok("<"),
        FilterOp::Le => Ok("<="),
        other => Err(format!("unsupported operator: {other:?}")),
    }
}

/// Translate a `usage_records` filter node into a parameterized `ClickHouse`
/// `WHERE` fragment, pushing each value onto `ctx` as a bind.
///
/// Identifiers resolve through [`record_column`]; an unmapped field is an error
/// (never interpolated). Values resolve through [`odata_value_to_bind`].
///
/// # Errors
///
/// Returns an error string when a field is not on the allowlist, an operator is
/// unsupported, a composite carries a non-`And`/`Or` operator, or a value
/// cannot be converted to a bind.
pub fn translate_record_filter<F: FilterField>(
    node: &FilterNode<F>,
    ctx: &mut SqlCtx,
) -> Result<String, String> {
    translate_filter(node, ctx, record_column)
}

/// Translate a `usage_type_catalog` filter node. Identical to
/// [`translate_record_filter`] but resolves identifiers through
/// [`usage_type_column`].
///
/// # Errors
///
/// Same conditions as [`translate_record_filter`].
pub fn translate_usage_type_filter<F: FilterField>(
    node: &FilterNode<F>,
    ctx: &mut SqlCtx,
) -> Result<String, String> {
    translate_filter(node, ctx, usage_type_column)
}

/// Flatten `node`'s top-level `AND` spine into its conjuncts, recursing into
/// nested `AND`s; any other node is a conjunct whole.
///
/// Callers translate each conjunct as its own `WHERE` clause rather than the
/// whole filter as one fragment, for two reasons: an empty `AND` (which the
/// gateway can send) would otherwise render as a bare `()`, which `ClickHouse`
/// rejects, and the `tenant_id` / `created_at` conjuncts the gateway sends
/// then stand on their own as fixed sorting-key predicates. An `OR` or `NOT`
/// is not a conjunction and stays whole, so the caller's semantics are
/// preserved exactly: `AND`-joining the conjuncts is the original filter.
///
/// Borrowed from the caller's `FilterNode`, so each conjunct is translated in
/// place rather than cloned. An empty `AND` yields no conjuncts.
#[must_use]
pub fn and_conjuncts<F: FilterField>(node: &FilterNode<F>) -> Vec<&FilterNode<F>> {
    let mut out = Vec::new();
    collect_and_conjuncts(node, &mut out);
    out
}

fn collect_and_conjuncts<'a, F: FilterField>(
    node: &'a FilterNode<F>,
    out: &mut Vec<&'a FilterNode<F>>,
) {
    if let FilterNode::Composite {
        op: FilterOp::And,
        children,
    } = node
    {
        for child in children {
            collect_and_conjuncts(child, out);
        }
    } else {
        out.push(node);
    }
}

/// Shared recursive walker parameterised over the column allowlist.
fn translate_filter<F: FilterField>(
    node: &FilterNode<F>,
    ctx: &mut SqlCtx,
    col: fn(&str) -> Option<&'static str>,
) -> Result<String, String> {
    match node {
        FilterNode::Binary { field, op, value } => {
            let column = col(field.name())
                .ok_or_else(|| format!("field not allowlisted: {}", field.name()))?;
            if let Some(text_fn) = TextFn::from_op(*op) {
                return translate_text_function(column, *op, text_fn, value, ctx);
            }
            let operator = op_sql(*op)?;
            let bind = odata_value_to_bind(value)?;
            let placeholder = bind.placeholder();
            ctx.push(bind);
            Ok(format!("{column} {operator} {placeholder}"))
        }
        FilterNode::InList { field, values } => {
            let column = col(field.name())
                .ok_or_else(|| format!("field not allowlisted: {}", field.name()))?;
            if values.is_empty() {
                return Err("IN list must not be empty".to_owned());
            }
            // Single value: an equality, so the planner sees a fixed key
            // column (see the module docs). Same bind, same semantics.
            if let [value] = values.as_slice() {
                let bind = odata_value_to_bind(value)?;
                let placeholder = bind.placeholder();
                ctx.push(bind);
                return Ok(format!("{column} = {placeholder}"));
            }
            let placeholders = values
                .iter()
                .map(|v| {
                    odata_value_to_bind(v).map(|b| {
                        let placeholder = b.placeholder();
                        ctx.push(b);
                        placeholder
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(format!("{column} IN ({})", placeholders.join(", ")))
        }
        FilterNode::Composite { op, children } => {
            let joiner = match op {
                FilterOp::And => " AND ",
                FilterOp::Or => " OR ",
                other => return Err(format!("invalid composite operator: {other:?}")),
            };
            let parts = children
                .iter()
                .map(|child| translate_filter(child, ctx, col))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("({})", parts.join(joiner)))
        }
        FilterNode::Not(inner) => Ok(format!("NOT ({})", translate_filter(inner, ctx, col)?)),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "translate_tests.rs"]
mod translate_tests;

//! Encoding of an [`ODataQuery`] into the URL query options a REST server binds.
//!
//! The server side of a list route parses `$filter`, `$orderby`, `$select`,
//! `limit` and `cursor` off the URL into an [`ODataQuery`]
//! (`toolkit::api::odata::extract_odata_query`). A client that holds an
//! [`ODataQuery`] built in code (a filter AST, a cursor taken from a previous
//! page) needs the reverse step to call such a route: [`encode_filter`] turns a
//! filter AST into `$filter` text, and the [`Serialize`] impl of [`ODataQuery`]
//! emits the whole option set, so a generated contract client can send an
//! `&ODataQuery` parameter as its query string.
//!
//! The encoding round-trips: [`encode_filter`] re-parses its own output with
//! [`crate::parse_filter_string`] and fails when the result differs from the
//! input AST. An AST the `$filter` grammar cannot express (a logical operator
//! as a comparison operand, an identifier that is not a property path, an
//! identifier the parser reads as a keyword) is therefore an error rather than
//! a request that filters on something else.
//!
//! Servers limit the length of `$filter` and `$orderby`, so the encoder writes
//! no optional whitespace: lists are separated by a bare comma. The remaining
//! spaces surround operators, where the `OData` grammar requires them.

use chrono::{Datelike as _, SecondsFormat};
use serde::ser::{Error as _, SerializeMap as _};
use serde::{Serialize, Serializer};

use crate::ast::{CompareOperator, Expr, Value};
use crate::{Error, ODataOrderBy, ODataQuery, SortDir};

/// Encode a filter AST as `OData` `$filter` text.
///
/// The output parses back to an equal AST with [`crate::parse_filter_string`],
/// which is what a REST server's `OData` extractor runs.
///
/// # Errors
///
/// Returns [`Error::InvalidFilter`] when the AST has no `$filter` spelling that
/// parses back to it.
pub fn encode_filter(expr: &Expr) -> Result<String, Error> {
    let mut out = String::new();
    write_expr(&mut out, expr)?;
    let parsed = crate::parse_filter_string(&out)
        .map_err(|e| unrepresentable(format!("encoded filter does not parse: {e}")))?;
    if parsed.as_expr() != expr {
        return Err(unrepresentable(
            "the filter has no $filter spelling that parses back to it".to_owned(),
        ));
    }
    Ok(out)
}

/// Encode an order as `$orderby` text (`field asc,other desc`), or `None` when
/// the order is empty.
///
/// # Errors
///
/// Returns [`Error::InvalidOrderByField`] when a field is not an `OData`
/// property path (identifiers joined by `/`): any other text could change the
/// meaning of the `$orderby` it is spliced into.
pub fn encode_orderby(order: &ODataOrderBy) -> Result<Option<String>, Error> {
    if order.is_empty() {
        return Ok(None);
    }
    let mut keys = Vec::with_capacity(order.0.len());
    for key in &order.0 {
        if !key.field.split('/').all(is_identifier) {
            return Err(Error::InvalidOrderByField(key.field.clone()));
        }
        let dir = match key.dir {
            SortDir::Asc => "asc",
            SortDir::Desc => "desc",
        };
        keys.push(format!("{} {dir}", key.field));
    }
    Ok(Some(keys.join(",")))
}

/// Serializes the query as the URL query options `extract_odata_query` binds:
/// `$filter`, `$orderby`, `$select`, `limit` and `cursor`.
///
/// A query with a cursor omits `$orderby`: the server takes the order from the
/// cursor and rejects a request carrying both. `$filter` is sent with the
/// cursor, because a cursor issued for a filter only continues that filter.
/// `filter_hash` is not sent; the server derives it from `$filter`.
impl Serialize for ODataQuery {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if let Some(filter) = &self.filter {
            let text = encode_filter(filter).map_err(S::Error::custom)?;
            map.serialize_entry("$filter", &text)?;
        }
        if let Some(cursor) = &self.cursor {
            let token = cursor.encode().map_err(S::Error::custom)?;
            map.serialize_entry("cursor", &token)?;
        } else if let Some(order) = encode_orderby(&self.order).map_err(S::Error::custom)? {
            map.serialize_entry("$orderby", &order)?;
        }
        if let Some(limit) = self.limit {
            map.serialize_entry("limit", &limit)?;
        }
        if let Some(select) = &self.select {
            map.serialize_entry("$select", &select.join(","))?;
        }
        map.end()
    }
}

fn unrepresentable(detail: String) -> Error {
    Error::InvalidFilter(detail)
}

/// Write `expr`. `and` binds tighter than `or` and both are left-associative,
/// so an operand is parenthesized exactly when the parser would otherwise
/// group it differently.
///
/// A chain of `and`/`or` is as deep as it is long, so its left side is read in a
/// loop: first the opening parentheses, then the operands from left to right.
fn write_expr(out: &mut String, expr: &Expr) -> Result<(), Error> {
    let mut chain = Vec::new();
    let mut first = expr;
    loop {
        match first {
            Expr::Or(left, right) => {
                let group_right = matches!(**right, Expr::Or(..));
                chain.push((" or ", &**right, group_right));
                first = left;
            }
            Expr::And(left, right) => {
                let group_right = matches!(**right, Expr::Or(..) | Expr::And(..));
                if matches!(**left, Expr::Or(..)) {
                    out.push('(');
                    chain.push((") and ", &**right, group_right));
                } else {
                    chain.push((" and ", &**right, group_right));
                }
                first = left;
            }
            _ => break,
        }
    }

    write_term(out, first)?;
    for (operator, right, group_right) in chain.into_iter().rev() {
        out.push_str(operator);
        write_grouped_if(out, right, group_right)?;
    }
    Ok(())
}

/// Write an expression that is not an `and` or an `or`.
fn write_term(out: &mut String, expr: &Expr) -> Result<(), Error> {
    match expr {
        Expr::Or(..) | Expr::And(..) => write_expr(out, expr)?,
        Expr::Not(inner) => {
            out.push_str("not (");
            write_expr(out, inner)?;
            out.push(')');
        }
        Expr::Compare(left, op, right) => {
            write_operand(out, left)?;
            out.push(' ');
            out.push_str(compare_keyword(*op));
            out.push(' ');
            write_operand(out, right)?;
        }
        Expr::In(left, items) => {
            write_operand(out, left)?;
            out.push_str(" in (");
            write_list(out, items)?;
            out.push(')');
        }
        Expr::Function(..) | Expr::Identifier(_) | Expr::Value(_) => write_operand(out, expr)?,
    }
    Ok(())
}

fn write_grouped_if(out: &mut String, expr: &Expr, group: bool) -> Result<(), Error> {
    if group {
        out.push('(');
        write_expr(out, expr)?;
        out.push(')');
        Ok(())
    } else {
        write_expr(out, expr)
    }
}

fn write_list(out: &mut String, items: &[Expr]) -> Result<(), Error> {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_expr(out, item)?;
    }
    Ok(())
}

/// Write an operand of a comparison or an `in`: the grammar admits a function
/// call, a literal or a property path there, never a logical expression.
fn write_operand(out: &mut String, expr: &Expr) -> Result<(), Error> {
    match expr {
        Expr::Function(name, args) => {
            check_identifier(name, "function name")?;
            out.push_str(name);
            out.push('(');
            write_list(out, args)?;
            out.push(')');
            Ok(())
        }
        Expr::Identifier(path) => {
            if !path.split('/').all(is_identifier) {
                return Err(unrepresentable(format!(
                    "`{path}` is not an OData property path"
                )));
            }
            out.push_str(path);
            Ok(())
        }
        Expr::Value(value) => write_value(out, value),
        Expr::Or(..) | Expr::And(..) | Expr::Not(_) | Expr::Compare(..) | Expr::In(..) => Err(
            unrepresentable("a logical expression cannot be a comparison operand".to_owned()),
        ),
    }
}

fn check_identifier(name: &str, what: &str) -> Result<(), Error> {
    if is_identifier(name) {
        Ok(())
    } else {
        Err(unrepresentable(format!(
            "`{name}` is not a valid OData {what}"
        )))
    }
}

/// `odataIdentifier` as the parser accepts it: a letter or `_`, then letters,
/// digits and `_`.
fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn compare_keyword(op: CompareOperator) -> &'static str {
    match op {
        CompareOperator::Eq => "eq",
        CompareOperator::Ne => "ne",
        CompareOperator::Gt => "gt",
        CompareOperator::Ge => "ge",
        CompareOperator::Lt => "lt",
        CompareOperator::Le => "le",
    }
}

fn write_value(out: &mut String, value: &Value) -> Result<(), Error> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        // Plain notation: the grammar has no exponent form.
        Value::Number(n) => out.push_str(&n.to_plain_string()),
        Value::Uuid(u) => out.push_str(&u.hyphenated().to_string()),
        Value::DateTime(dt) => {
            check_year(dt.year())?;
            out.push_str(&dt.to_rfc3339_opts(SecondsFormat::AutoSi, true));
        }
        Value::Date(d) => {
            check_year(d.year())?;
            out.push_str(&d.format("%Y-%m-%d").to_string());
        }
        // A leap second is written `23:59:60`, which the parser reads back. One
        // off a minute boundary has no such spelling; `encode_filter` refuses
        // it because it does not parse back to the same value.
        Value::Time(t) => out.push_str(&t.format("%H:%M:%S%.f").to_string()),
        Value::String(s) => {
            out.push('\'');
            out.push_str(&s.replace('\'', "''"));
            out.push('\'');
        }
    }
    Ok(())
}

/// The grammar's dates have exactly four year digits.
fn check_year(year: i32) -> Result<(), Error> {
    if (0..=9999).contains(&year) {
        Ok(())
    } else {
        Err(unrepresentable(format!(
            "year {year} has no four-digit $filter spelling"
        )))
    }
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod wire_tests;

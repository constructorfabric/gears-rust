//! RG filter normalization. GTS type predicates are matched through the local
//! identity dictionary in SQL.

use sea_orm::sea_query::Expr as SqlExpr;
use sea_orm::{Condition, EntityTrait, ExprTrait};
use toolkit_db::odata::sea_orm_filter::{
    FieldToColumn, FilterPredicate, filter_node_to_condition_with, filter_predicate_to_condition,
};
use toolkit_db::secure::{Scoped, SecureSelect};
use toolkit_odata::ODataQuery;
use toolkit_odata::ast::{Expr, Value};
use toolkit_odata::filter::{
    FieldKind, FilterField, FilterNode, FilterOp, convert_expr_to_filter_node,
};
use uuid::Uuid;

use super::gts_type_dict;
use crate::domain::error::DomainError;

/// Apply the resolved filter once, preserving the caller's scope and original
/// filter hash for pagination, and clear the AST to prevent a second application.
pub(super) fn prepare_filter<F, M, E>(
    mut select: SecureSelect<E, Scoped>,
    query: &ODataQuery,
    type_field: F,
    bind_budget: usize,
) -> Result<(SecureSelect<E, Scoped>, ODataQuery), DomainError>
where
    F: FilterField,
    M: FieldToColumn<F>,
    E: EntityTrait,
{
    if let Some(ast) = query.filter.as_deref() {
        let validated = validate_filter::<F>(ast)?;
        // Reject an oversized filter before allocating its SQL subqueries.
        if filter_bind_count(&validated) > bind_budget {
            return Err(DomainError::validation(format!(
                "filter exceeds the {bind_budget} bind parameter budget"
            )));
        }
        let condition = filter_to_condition::<F, M>(&validated, type_field)?;
        select = select.filter(condition);
    }
    let mut query = query.clone();
    query.filter = None;
    Ok((select, query))
}

fn filter_bind_count<F>(node: &FilterNode<F>) -> usize
where
    F: FilterField,
{
    let mut count = 0;
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        match node {
            FilterNode::Binary { .. } => count += 1,
            FilterNode::InList { values, .. } => count += values.len(),
            FilterNode::Not(child) => pending.push(child),
            FilterNode::Composite { children, .. } => pending.extend(children),
        }
    }
    count
}

fn invalid_filter(detail: impl std::fmt::Display) -> DomainError {
    DomainError::validation(format!("invalid $filter: {detail}"))
}

/// Accept quoted UUIDs only for UUID fields. Keep the caller's AST and filter
/// hash intact so cursor validation continues to describe the public query.
pub(super) fn validate_filter<F: FilterField>(ast: &Expr) -> Result<FilterNode<F>, DomainError> {
    let mut normalized = ast.clone();
    normalize_uuids::<F>(&mut normalized)?;
    convert_expr_to_filter_node::<F>(&normalized).map_err(invalid_filter)
}

fn normalize_uuids<F: FilterField>(expr: &mut Expr) -> Result<(), DomainError> {
    // The operand on top is the leftmost one, so the first wrong literal is reported.
    let mut pending = vec![expr];
    while let Some(expr) = pending.pop() {
        match expr {
            Expr::And(left, right) | Expr::Or(left, right) => {
                pending.push(right);
                pending.push(left);
            }
            Expr::Not(inner) => pending.push(inner),
            Expr::Compare(left, _, right) => normalize_uuid_literal::<F>(left, right)?,
            Expr::In(left, values) => {
                for value in values {
                    normalize_uuid_literal::<F>(left, value)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn normalize_uuid_literal<F: FilterField>(
    left: &Expr,
    right: &mut Expr,
) -> Result<(), DomainError> {
    if let Expr::Identifier(name) = left
        && let Some(field) = F::from_name(name)
        && field.kind() == FieldKind::Uuid
        && let Expr::Value(Value::String(raw)) = right
    {
        let uuid = Uuid::parse_str(raw).map_err(|_| {
            DomainError::validation(format!(
                "invalid $filter: field {} expects a valid UUID",
                field.name()
            ))
        })?;
        *right = Expr::Value(Value::Uuid(uuid));
    }
    Ok(())
}

/// Lets the shared lowering, whose errors are strings, return a [`DomainError`].
struct LoweringError(DomainError);

impl From<String> for LoweringError {
    fn from(detail: String) -> Self {
        Self(invalid_filter(detail))
    }
}

impl From<DomainError> for LoweringError {
    fn from(error: DomainError) -> Self {
        Self(error)
    }
}

/// Lower GTS type filters (`eq`, `ne` and `in` on strings) through a dictionary
/// subquery. Unknown identifiers contribute no keys, so `eq` and `in` match
/// nothing for them and `ne` matches every row. Non-null keys preserve this
/// behavior in compound predicates. Other fields use the shared lowering.
fn filter_to_condition<F, M>(node: &FilterNode<F>, type_field: F) -> Result<Condition, DomainError>
where
    F: FilterField,
    M: FieldToColumn<F>,
{
    filter_node_to_condition_with(node, &|predicate| match predicate {
        FilterPredicate::Binary { field, op, value } if field == type_field => {
            let keys = gts_type_dict::keys_subquery([type_path(value, field.name())?.to_owned()]);
            let column = SqlExpr::col(M::map_field(field));
            match op {
                FilterOp::Eq => Ok(Condition::all().add(column.in_subquery(keys))),
                FilterOp::Ne => Ok(Condition::all().add(column.not_in_subquery(keys))),
                _ => Err(invalid_filter(format!(
                    "field {} supports only eq, ne, and in",
                    field.name()
                ))
                .into()),
            }
        }
        FilterPredicate::InList { field, values } if field == type_field => {
            if values.is_empty() {
                return Err(invalid_filter("IN list must not be empty").into());
            }
            let paths = values
                .iter()
                .map(|v| type_path(v, field.name()).map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()?;
            let column = SqlExpr::col(M::map_field(field));
            Ok(Condition::all().add(column.in_subquery(gts_type_dict::keys_subquery(paths))))
        }
        other => Ok(filter_predicate_to_condition::<F, M>(other)?),
    })
    .map_err(|LoweringError(error)| error)
}

pub(super) fn type_path<'a>(value: &'a Value, field: &str) -> Result<&'a str, DomainError> {
    let Value::String(raw) = value else {
        return Err(invalid_filter(format!(
            "field {field} expects a GTS type path string"
        )));
    };
    Ok(raw)
}

#[cfg(test)]
#[path = "odata_filter_tests.rs"]
mod tests;

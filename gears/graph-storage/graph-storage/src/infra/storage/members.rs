//! Membership tests whose statement text does not depend on the list.
//!
//! `IN ($1, ..., $N)` is a different statement for every `N`: PostgreSQL
//! plans each length on its own and `pg_stat_statements` keeps one entry per
//! length (PostgreSQL 17 does not squash the list).
//!
//! [`Members::among`] binds the list as one array, `= ANY($1)`, so the text
//! is fixed. One value is the exception and binds as `= $1`: the planner
//! turns `IN ($1)` into an equality, and only an equality on
//! `gts_node_type_id` lets a listing walk `(tenant_id, gts_node_type_id,
//! node_key)` in key order (m0009); `= ANY('{t}')` reads the same type
//! through a filter. Two shapes per call site, not one per length.
//!
//! [`Members::not_among`] binds one array too, but as
//! `NOT IN (SELECT unnest($1))`, not `<> ALL($1)`. An exclusion is a filter,
//! never an index condition, so its cost is one lookup per row read.
//! PostgreSQL hashes `<> ALL` only for a constant array: once a fixed text
//! moves to a generic plan the array is a parameter, and every row is
//! compared with the whole list. A subquery is hashed under either plan.

use sea_orm::ColumnTrait;
use sea_orm::sea_query::postgres_array::NotU8;
use sea_orm::sea_query::{Expr, Func, Query, Value};

/// `column IN (values)` / `column NOT IN (values)`, bound as one array.
pub trait Members: ColumnTrait {
    /// `column = $1` for one value, `column = ANY($1)` for any other count.
    /// An empty list matches nothing, as `IN ()` does.
    fn among<V, I>(&self, values: I) -> Expr
    where
        V: Into<Value> + NotU8,
        I: IntoIterator<Item = V>,
    {
        let mut values: Vec<V> = values.into_iter().collect();
        if values.len() == 1
            && let Some(only) = values.pop()
        {
            return self.eq(only);
        }
        self.eq_any(values)
    }

    /// `column <> $1` for one value, `column NOT IN (SELECT unnest($1))` for
    /// more. An empty list matches everything, as `NOT IN ()` does.
    fn not_among<V, I>(&self, values: I) -> Expr
    where
        V: Into<Value> + NotU8,
        I: IntoIterator<Item = V>,
    {
        let mut values: Vec<V> = values.into_iter().collect();
        if values.len() == 1
            && let Some(only) = values.pop()
        {
            return self.ne(only);
        }
        let values: Vec<Value> = values.into_iter().map(Into::into).collect();
        let Some(first) = values.first() else {
            return self.is_not_in(std::iter::empty::<V>());
        };
        let array = Value::Array(first.array_type(), Some(Box::new(values)));
        self.not_in_subquery(
            Query::select()
                .expr(Func::cust("unnest").arg(Expr::val(array)))
                .take(),
        )
    }
}

impl<C: ColumnTrait> Members for C {}

#[cfg(test)]
mod tests {
    use sea_orm::sea_query::{ArrayType, Value};
    use sea_orm::{DbBackend, EntityTrait as _, QueryFilter as _, QueryTrait as _};

    use super::Members as _;
    use crate::infra::storage::entity::node;

    fn render(condition: sea_orm::sea_query::Expr) -> (String, usize) {
        let statement = node::Entity::find()
            .filter(condition)
            .build(DbBackend::Postgres);
        let values = statement.values.map_or(0, |values| values.0.len());
        (statement.sql, values)
    }

    #[test]
    fn a_list_binds_as_one_array_whatever_its_length() {
        for length in [2_i64, 1_000] {
            let statement = node::Entity::find()
                .filter(node::Column::Id.among(0..length))
                .build(DbBackend::Postgres);
            assert!(
                statement.sql.ends_with(r#"WHERE "node"."id" = ANY($1)"#),
                "{}",
                statement.sql
            );
            assert_eq!(
                statement.values.expect("one bound value").0,
                vec![Value::Array(
                    ArrayType::BigInt,
                    Some(Box::new((0..length).map(Value::from).collect())),
                )],
            );
        }
    }

    /// One value is an equality, so the listing index can supply key order.
    #[test]
    fn one_value_binds_as_an_equality() {
        let (sql, values) = render(node::Column::GtsNodeTypeId.among([7_i32]));
        assert!(sql.ends_with(r#""node"."gts_node_type_id" = $1"#), "{sql}");
        assert_eq!(values, 1);
        let (sql, _) = render(node::Column::NodeKey.not_among(["k".to_owned()]));
        assert!(sql.ends_with(r#""node"."node_key" <> $1"#), "{sql}");
    }

    #[test]
    fn an_empty_list_keeps_the_in_semantics() {
        let inlined = |condition| {
            node::Entity::find()
                .filter(condition)
                .build(DbBackend::Postgres)
                .to_string()
        };
        let none = inlined(node::Column::Id.among(Vec::<i64>::new()));
        assert!(none.ends_with("1 = 2"), "matches nothing: {none}");
        let all = inlined(node::Column::Id.not_among(Vec::<i64>::new()));
        assert!(all.ends_with("1 = 1"), "excludes nothing: {all}");
    }

    /// The subquery is what keeps the exclusion hashed under a generic plan;
    /// `pg_conformance` plans this same condition.
    #[test]
    fn a_longer_exclusion_binds_as_one_unnested_array() {
        let statement = node::Entity::find()
            .filter(node::Column::NodeKey.not_among(["a".to_owned(), "b".to_owned()]))
            .build(DbBackend::Postgres);
        assert!(
            statement
                .sql
                .ends_with(r#"WHERE "node"."node_key" NOT IN (SELECT unnest($1))"#),
            "{}",
            statement.sql
        );
        assert_eq!(
            statement.values.expect("one bound value").0,
            vec![Value::Array(
                ArrayType::String,
                Some(Box::new(vec!["a".into(), "b".into()])),
            )],
        );
    }
}

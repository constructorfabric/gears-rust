//! Membership tests whose statement text does not depend on the list.
//!
//! `IN ($1, ..., $N)` is a different statement for every `N`: PostgreSQL
//! plans each length on its own and `pg_stat_statements` keeps one entry per
//! length (PostgreSQL 17 does not squash the list). A busy graph held 2 674
//! such entries and 37.7 MB of their text.
//!
//! [`Members::among`] binds the list as one array, `= ANY($1)`, so the text
//! is fixed. One value is the exception and binds as `= $1`: the planner
//! turns `IN ($1)` into an equality, and only an equality on
//! `gts_node_type_id` lets a listing walk `(tenant_id, gts_node_type_id,
//! node_key)` in key order (m0009); `= ANY('{t}')` reads the same type
//! through a filter. Two shapes per call site, not one per length.

use sea_orm::ColumnTrait;
use sea_orm::sea_query::postgres_array::NotU8;
use sea_orm::sea_query::{Expr, Value};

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

    /// `column <> $1` for one value, `column <> ALL($1)` for any other count.
    /// An empty list matches everything, as `NOT IN ()` does.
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
        self.ne_all(values)
    }
}

impl<C: ColumnTrait> Members for C {}

#[cfg(test)]
mod tests {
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
        let (two, two_values) = render(node::Column::Id.among(vec![1_i64, 2]));
        let (many, many_values) = render(node::Column::Id.among(0_i64..1_000));
        assert_eq!(two, many, "the text must not vary with the length");
        assert!(two.contains("= ANY("), "{two}");
        assert!(!two.contains(" IN ("), "{two}");
        assert_eq!((two_values, many_values), (1, 1));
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

    #[test]
    fn a_longer_exclusion_binds_as_one_array() {
        let (sql, values) =
            render(node::Column::NodeKey.not_among(["a".to_owned(), "b".to_owned()]));
        assert!(sql.contains("<> ALL("), "{sql}");
        assert_eq!(values, 1);
    }
}

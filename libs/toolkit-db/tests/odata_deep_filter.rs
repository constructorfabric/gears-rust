#![expect(clippy::unwrap_used, reason = "helpers outside the test functions")]

//! A `$filter` at the limits of the parser becomes SQL without a deep recursion, on the typed
//! path (`filter_node_to_condition`) and on the legacy one (`expr_to_condition`).
//!
//! A chain `a or b or c ...` is a tree that is as deep as the chain is long. The conversions
//! read it in a loop and build a balanced condition, so neither the stack nor the depth limit
//! of `SQLite` depends on the length of the chain.

use sea_orm::entity::prelude::*;
use sea_orm::{Condition, DbBackend, QueryFilter, QueryTrait};
use toolkit_db::odata::{
    FieldMap, FieldToColumn, FilterConditionError, FilterPredicate, expr_to_condition,
    filter_node_to_condition, filter_node_to_condition_with, filter_predicate_to_condition,
};
use toolkit_odata::filter::{
    FieldKind, FilterField, FilterNode, FilterOp, ODataValue, parse_odata_filter,
};

mod ent {
    use sea_orm::entity::prelude::*;

    #[derive(Debug, Clone, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "t")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Id;

impl FilterField for Id {
    const FIELDS: &'static [Self] = &[Self];

    fn name(&self) -> &'static str {
        "id"
    }

    fn kind(&self) -> FieldKind {
        FieldKind::I64
    }
}

struct Mapper;

impl FieldToColumn<Id> for Mapper {
    type Column = ent::Column;

    fn map_field(_: Id) -> ent::Column {
        ent::Column::Id
    }
}

/// The text after `WHERE`, without the quoted names.
fn render(condition: Condition) -> String {
    let sql = ent::Entity::find()
        .filter(condition)
        .build(DbBackend::Sqlite)
        .to_string();
    let (_, filter) = sql.split_once(" WHERE ").unwrap();
    filter.replace('"', "")
}

fn typed(raw: &str) -> String {
    let node = parse_odata_filter::<Id>(raw).unwrap();
    render(filter_node_to_condition::<Id, Mapper>(&node).unwrap())
}

fn legacy(raw: &str) -> String {
    let parsed = toolkit_odata::parse_filter_string(raw).unwrap();
    let fields = FieldMap::<ent::Entity>::new().insert("id", ent::Column::Id, FieldKind::I64);
    render(expr_to_condition::<ent::Entity>(parsed.as_expr(), &fields).unwrap())
}

/// Runs `f` on a thread with `mib` MiB of stack. An overflow aborts the test process.
fn on_stack(mib: usize, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(mib * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

/// `id eq 0 or id eq 1 or ...` with `operators` operators.
fn chain(operator: &str, operators: usize) -> String {
    let terms: Vec<_> = (0..=operators).map(|i| format!("id eq {i}")).collect();
    terms.join(operator)
}

/// 1000 operators is the most the parser accepts. A worker thread has 2 MiB, so 1 MiB
/// leaves room for the callers.
#[test]
fn the_longest_chain_needs_little_stack_and_keeps_every_operand() {
    for (operator, keyword) in [(" or ", " OR "), (" and ", " AND ")] {
        on_stack(1, move || {
            let raw = chain(operator, 1000);
            let expected: Vec<_> = (0..=1000).map(|i| format!("id = {i}")).collect();
            for sql in [typed(&raw), legacy(&raw)] {
                let flat = sql.replace(['(', ')'], "");
                assert!(flat.split(keyword).eq(&expected), "{operator}: {flat:.200}");
            }
        });
    }
}

/// The nesting of the condition grows with the logarithm of the length. `SQLite` refuses
/// a depth of more than 1000, which a plain chain of 1000 comparisons exceeds.
#[test]
fn the_longest_chain_is_a_shallow_condition() {
    let raw = chain(" or ", 1000);
    for sql in [typed(&raw), legacy(&raw)] {
        let mut depth = 0_usize;
        let mut deepest = 0;
        for c in sql.chars() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            deepest = deepest.max(depth);
        }
        assert!((1..=10).contains(&deepest), "{deepest} levels");
    }
}

/// The nesting limit of the parser is 100, and `not (` is two levels. As above, 1 MiB leaves
/// room for the callers.
#[test]
fn the_deepest_nesting_fits_half_the_stack_of_a_worker_thread() {
    on_stack(1, || {
        for raw in [
            format!("{}id eq 1{}", "not (".repeat(50), ")".repeat(50)),
            format!("{}id eq 1{}", "id eq 0 or (".repeat(100), ")".repeat(100)),
            format!("{}id eq 1{}", "id eq 0 and (".repeat(100), ")".repeat(100)),
            format!(
                "{}id eq 1{}",
                "id eq 0 or (id eq 0 and (".repeat(50),
                "))".repeat(50)
            ),
            format!(
                "{}id eq 1{}",
                "((".repeat(50),
                " or id eq 0) and id eq 0)".repeat(50)
            ),
        ] {
            assert_eq!(typed(&raw), legacy(&raw));
        }
    });
}

#[test]
fn chains_keep_the_order_and_the_grouping_of_the_filter() {
    for (raw, expected) in [
        ("id eq 1 or id eq 2", "id = 1 OR id = 2"),
        (
            "id eq 1 or id eq 2 or id eq 3",
            "id = 1 OR id = 2 OR id = 3",
        ),
        (
            "id eq 1 or id eq 2 or id eq 3 or id eq 4",
            "id = 1 OR id = 2 OR (id = 3 OR id = 4)",
        ),
        (
            "id eq 1 or id eq 2 and id eq 3 or id eq 4",
            "id = 1 OR (id = 2 AND id = 3) OR id = 4",
        ),
        (
            "(id eq 1 or id eq 2) and id eq 3 and id eq 4",
            "(id = 1 OR id = 2) AND id = 3 AND id = 4",
        ),
        (
            "id eq 1 or (id eq 2 or id eq 3)",
            "id = 1 OR (id = 2 OR id = 3)",
        ),
        (
            "not (id eq 1 or id eq 2) and id eq 3",
            "(NOT (id = 1 OR id = 2)) AND id = 3",
        ),
    ] {
        assert_eq!(typed(raw), expected, "typed path: {raw}");
        assert_eq!(legacy(raw), expected, "legacy path: {raw}");
    }
}

/// A `FilterNode` built in code can have any number of children, which the parser never makes.
#[test]
fn composites_that_the_parser_does_not_make() {
    let eq = |i: i64| FilterNode::binary(Id, FilterOp::Eq, ODataValue::Number(i.into()));
    let sql = |node: &FilterNode<Id>| render(filter_node_to_condition::<Id, Mapper>(node).unwrap());

    let three = FilterNode::or(vec![eq(1), eq(2), eq(3)]);
    assert_eq!(sql(&three), "id = 1 OR id = 2 OR id = 3");
    let nested = FilterNode::or(vec![FilterNode::or(vec![eq(1), eq(2)]), eq(3)]);
    assert_eq!(sql(&nested), "id = 1 OR id = 2 OR id = 3");
    assert_eq!(sql(&FilterNode::and(vec![eq(1)])), "id = 1");

    // No alternative matches nothing; no requirement matches everything.
    let empty_or = FilterNode::or(vec![FilterNode::or(vec![]), eq(1)]);
    assert_eq!(sql(&empty_or), "FALSE OR id = 1");
    let empty_and = FilterNode::and(vec![FilterNode::and(vec![]), eq(1)]);
    assert_eq!(sql(&empty_and), "TRUE AND id = 1");

    let bad = FilterNode::Composite {
        op: FilterOp::Eq,
        children: vec![eq(1)],
    };
    filter_node_to_condition::<Id, Mapper>(&bad).expect_err("`eq` does not join conditions");
}

/// The first operand that is wrong is the one in the error, as in the text of the filter.
#[test]
fn the_error_names_the_first_wrong_operand() {
    let raw = "id eq 1 or first eq 1 or second eq 1";
    let typed = parse_odata_filter::<Id>(raw).unwrap_err().to_string();
    assert!(typed.contains("first"), "{typed}");
    let parsed = toolkit_odata::parse_filter_string(raw).unwrap();
    let fields = FieldMap::<ent::Entity>::new().insert("id", ent::Column::Id, FieldKind::I64);
    let legacy = expr_to_condition::<ent::Entity>(parsed.as_expr(), &fields)
        .unwrap_err()
        .to_string();
    assert!(legacy.contains("first"), "{legacy}");
}

/// An error of a caller that is not a string.
#[derive(Debug, PartialEq)]
enum Refused {
    Value(ODataValue),
    List,
}

/// The caller converts the predicates and only those, and this crate joins them.
#[test]
fn a_caller_can_convert_the_predicates_itself() {
    let node =
        parse_odata_filter::<Id>("not (id eq 1 or id in (2, 3)) and id eq 4 and id eq 5").unwrap();
    let predicate = |predicate: FilterPredicate<'_, Id>| match predicate {
        FilterPredicate::InList { .. } => Ok(Condition::all().add(ent::Column::Id.is_null())),
        other @ FilterPredicate::Binary { .. } => {
            filter_predicate_to_condition::<Id, Mapper>(other)
        }
    };
    assert_eq!(
        render(filter_node_to_condition_with(&node, predicate).unwrap()),
        "(NOT (id = 1 OR t.id IS NULL)) AND id = 4 AND id = 5"
    );

    let refuse = |predicate: FilterPredicate<'_, Id>| {
        Err::<Condition, _>(match predicate {
            FilterPredicate::Binary { value, .. } => Refused::Value(value.clone()),
            FilterPredicate::InList { .. } => Refused::List,
        })
    };
    let error = filter_node_to_condition_with(&node, refuse).unwrap_err();
    let first = Refused::Value(ODataValue::Number(1.into()));
    assert_eq!(error, FilterConditionError::Predicate(first));

    let bad = FilterNode::Composite {
        op: FilterOp::Eq,
        children: vec![],
    };
    let error = filter_node_to_condition_with(&bad, refuse).unwrap_err();
    assert_eq!(error, FilterConditionError::InvalidComposite(FilterOp::Eq));
}

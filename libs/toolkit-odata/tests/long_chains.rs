//! A chain of `and`/`or` is a tree that is as deep as the chain is long. The readers of the
//! tree take its left side in a loop, and what they return does not change.

use toolkit_odata::ast::{Expr, LogicalOperator};
use toolkit_odata::filter::{FieldKind, FilterField, FilterNode, FilterOp, parse_odata_filter};
use toolkit_odata::pagination::{normalize_filter_for_hash, short_filter_hash};
use toolkit_odata::parse_filter_string;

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

/// `or` around the operator as text, `(or (or 1 2) 3)`, to compare the shape of a node.
fn shape(node: &FilterNode<Id>) -> String {
    match node {
        FilterNode::Binary { value, .. } => match value {
            toolkit_odata::filter::ODataValue::Number(n) => n.to_string(),
            other => panic!("{other:?}"),
        },
        FilterNode::Composite { op, children } => {
            let children: Vec<_> = children.iter().map(shape).collect();
            format!("({op} {})", children.join(" "))
        }
        FilterNode::Not(inner) => format!("(not {})", shape(inner)),
        FilterNode::InList { .. } => panic!("no `in` in these filters"),
    }
}

/// 1000 operators is the most the parser accepts. An overflow aborts the test process.
#[test]
fn the_longest_chain_needs_little_stack() {
    for operator in [" or ", " and "] {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || {
                let raw = vec!["id eq 1"; 1001].join(operator);
                let parsed = parse_filter_string(&raw).unwrap();
                assert_eq!(parsed.node_count(), 1001 * 3 + 1000);
                assert!(short_filter_hash(Some(parsed.as_expr())).is_some());
                let node = parse_odata_filter::<Id>(&raw).unwrap();
                assert!(matches!(node, FilterNode::Composite { .. }));
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[test]
fn a_chain_splits_into_operands_in_the_order_of_the_text() {
    use LogicalOperator::{And, Or};
    let id = |name: &str| Expr::Identifier(name.to_owned());

    let single = id("a");
    assert_eq!(single.split_chain(), (&id("a"), vec![]));
    let negated = !id("a").or(id("b"));
    assert_eq!(negated.split_chain(), (&negated, vec![]));

    let group = id("c").or(id("d"));
    let chain = id("a").or(id("b")).and(group.clone()).or(id("e"));
    assert_eq!(
        chain.split_chain(),
        (
            &id("a"),
            vec![(Or, &id("b")), (And, &group), (Or, &id("e"))]
        )
    );
}

/// Gears match on the two children of each operator.
#[test]
fn a_filter_node_keeps_two_children_for_each_operator() {
    for (raw, expected) in [
        ("id eq 1 or id eq 2 or id eq 3", "(or (or 1 2) 3)"),
        ("id eq 1 or (id eq 2 or id eq 3)", "(or 1 (or 2 3))"),
        (
            "id eq 1 and id eq 2 or id eq 3 and id eq 4",
            "(or (and 1 2) (and 3 4))",
        ),
        (
            "(id eq 1 or id eq 2) and not (id eq 3 and id eq 4)",
            "(and (or 1 2) (not (and 3 4)))",
        ),
    ] {
        assert_eq!(shape(&parse_odata_filter::<Id>(raw).unwrap()), expected);
    }
    assert!(matches!(
        parse_odata_filter::<Id>("id eq 1 or id eq 2").unwrap(),
        FilterNode::Composite {
            op: FilterOp::Or,
            ..
        }
    ));
}

/// An issued cursor carries the hash of this text, so the text must not change.
#[test]
fn the_text_of_the_cursor_hash_is_stable() {
    let parsed =
        parse_filter_string("(a eq 1 or b eq 2) and not (c eq 3 or d) and e in (1, 2)").unwrap();
    assert_eq!(
        normalize_filter_for_hash(parsed.as_expr()),
        "AND(AND(OR(CMP(ID(a),EQ,NUM(1)),CMP(ID(b),EQ,NUM(2))),\
         NOT(OR(CMP(ID(c),EQ,NUM(3)),ID(d)))),IN(ID(e),NUM(1),NUM(2)))"
    );
}

/// The same for each operator, function and kind of literal.
#[test]
fn the_text_of_each_predicate_in_the_cursor_hash_is_stable() {
    for (raw, expected) in [
        ("a eq null", "CMP(ID(a),EQ,NULL)"),
        ("a ne true", "CMP(ID(a),NE,BOOL(true))"),
        ("a gt 1.50", "CMP(ID(a),GT,NUM(1.5))"),
        ("a ge 'It''s'", "CMP(ID(a),GE,STR(It's))"),
        ("a lt 2026-12-31", "CMP(ID(a),LT,DATE(2026-12-31))"),
        ("a le 23:59:01.250", "CMP(ID(a),LE,TIME(23:59:01.250))"),
        (
            "a eq 2026-01-02T03:04:05Z",
            "CMP(ID(a),EQ,DATETIME(2026-01-02T03:04:05.000000000Z))",
        ),
        (
            "a eq 01234567-89AB-cdef-0123-456789abcdef",
            "CMP(ID(a),EQ,UUID(01234567-89ab-cdef-0123-456789abcdef))",
        ),
        ("contains(Name,'X')", "FN(contains,ID(name),STR(X))"),
    ] {
        let parsed = parse_filter_string(raw).unwrap();
        assert_eq!(normalize_filter_for_hash(parsed.as_expr()), expected);
    }
}

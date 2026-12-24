use super::*;
use resource_group_sdk::odata::{GroupFilterField, MembershipFilterField};
use sea_orm::sea_query::{Asterisk, Query, SqliteQueryBuilder};
use toolkit::api::odata::{MAX_FILTER_LEN, MAX_NODES};
use toolkit_odata::parse_filter_string;

use crate::infra::storage::entity::resource_group::Entity as GroupEntity;
use crate::infra::storage::entity::resource_group_membership::Entity as MembershipEntity;
use crate::infra::storage::odata_mapper::{GroupODataMapper, MembershipODataMapper};

const ID: &str = "019f1d85-e3a3-7670-ae2a-0257e3777fb7";

#[test]
fn quoted_uuid_normalization_covers_comparisons_lists_and_nested_expressions() {
    for filter in [
        format!("group_id eq '{ID}'"),
        format!("group_id ne '{ID}'"),
        format!("group_id in ('{ID}', {ID})"),
        format!("not (group_id eq '{ID}') or (group_id eq '{ID}' and resource_id eq '{ID}')"),
    ] {
        let parsed = parse_filter_string(&filter).expect("valid syntax");
        let normalized = validate_filter::<MembershipFilterField>(parsed.as_expr())
            .expect("quoted UUID accepted");
        assert_membership_values(&normalized);
    }
}

fn assert_membership_values(node: &FilterNode<MembershipFilterField>) {
    match node {
        FilterNode::Binary { field, value, .. } => assert_membership_value(*field, value),
        FilterNode::InList { field, values } => {
            for value in values {
                assert_membership_value(*field, value);
            }
        }
        FilterNode::Composite { children, .. } => {
            for child in children {
                assert_membership_values(child);
            }
        }
        FilterNode::Not(inner) => assert_membership_values(inner),
    }
}

fn assert_membership_value(field: MembershipFilterField, value: &Value) {
    match (field, value) {
        (MembershipFilterField::GroupId, Value::Uuid(id)) => assert_eq!(id.to_string(), ID),
        (MembershipFilterField::ResourceId, Value::String(id)) => assert_eq!(id, ID),
        other => panic!("unexpected field/value: {other:?}"),
    }
}

#[test]
fn quoted_uuid_policy_is_shared_with_group_filters() {
    for field in ["id", "tenant_id", "hierarchy/parent_id"] {
        let parsed = parse_filter_string(&format!("{field} eq '{ID}'")).expect("valid syntax");
        validate_filter::<GroupFilterField>(parsed.as_expr()).expect("quoted UUID accepted");
    }
}

#[test]
fn invalid_uuid_and_wrong_literal_types_are_validation_errors() {
    for filter in [
        "group_id eq 'invalid'",
        "group_id eq 123",
        "group_id in ('invalid')",
    ] {
        let parsed = parse_filter_string(filter).expect("valid syntax");
        let error = validate_filter::<MembershipFilterField>(parsed.as_expr())
            .expect_err("invalid UUID must fail");
        assert!(matches!(error, DomainError::Validation { .. }));
        assert!(error.to_string().contains("group_id"));
    }
}

fn lower(node: &FilterNode<MembershipFilterField>) -> Result<Condition, DomainError> {
    filter_to_condition::<MembershipFilterField, MembershipODataMapper>(
        node,
        MembershipFilterField::ResourceType,
    )
}

/// Reject unsupported operations regardless of their position in the logical tree.
#[test]
fn type_predicates_reject_nested_operators_and_non_strings() {
    use MembershipFilterField::{ResourceId, ResourceType};
    for (op, value) in [
        (FilterOp::Gt, Value::String("type".into())),
        (FilterOp::Contains, Value::String("type".into())),
        (FilterOp::Eq, Value::Null),
        (FilterOp::Eq, Value::Number(42.into())),
    ] {
        let invalid = FilterNode::binary(ResourceType, op, value);
        let other = FilterNode::binary(ResourceId, FilterOp::Eq, Value::String("id".into()));
        for tree in [
            FilterNode::Not(Box::new(invalid.clone())),
            FilterNode::and(vec![other.clone(), invalid.clone()]),
            FilterNode::or(vec![other, invalid]),
        ] {
            let error = lower(&tree).unwrap_err();
            assert!(matches!(error, DomainError::Validation { .. }));
        }
    }
    for value in [Value::Null, Value::Number(42.into())] {
        let tree = FilterNode::InList {
            field: ResourceType,
            values: vec![Value::String("known".into()), value],
        };
        assert!(lower(&tree).is_err());
    }
}

fn render(filter: &str) -> String {
    let parsed = parse_filter_string(filter).expect("valid syntax");
    let node = validate_filter::<MembershipFilterField>(parsed.as_expr()).expect("valid filter");
    Query::select()
        .column(Asterisk)
        .from(MembershipEntity)
        .cond_where(lower(&node).expect("lowered"))
        .to_string(SqliteQueryBuilder)
}

/// GTS type predicates go through the dictionary in SQL: no key lookup or
/// creation beforehand, and an unknown identifier simply contributes no key,
/// so `eq`/`in` select nothing, `ne` selects everything, and `not`/`or` keep
/// their meaning.
#[test]
fn type_predicates_match_dictionary_keys_in_a_subquery() {
    const T: &str = "gts.cf.core.rg.group.v2~x.test.member.v1~";
    let keys = format!(r#"(SELECT "id" FROM "gts_type" WHERE "gts_type"."schema_id" IN ('{T}'))"#);
    let eq = render(&format!("resource_type eq '{T}'"));
    assert!(eq.contains(&format!(r#""gts_type_id" IN {keys}"#)), "{eq}");
    let ne = render(&format!("resource_type ne '{T}'"));
    assert!(
        ne.contains(&format!(r#""gts_type_id" NOT IN {keys}"#)),
        "{ne}"
    );
    let not = render(&format!("not (resource_type eq '{T}')"));
    assert!(
        not.contains(&format!(r#"NOT "gts_type_id" IN {keys}"#)),
        "{not}"
    );
    let list = render(&format!(
        "resource_type in ('{T}', 'gts.other~') or resource_id eq 'r'"
    ));
    assert!(
        list.contains(&format!(
            r#""gts_type_id" IN (SELECT "id" FROM "gts_type" WHERE "gts_type"."schema_id" IN ('{T}', 'gts.other~'))"#
        )) && list.contains(r#" OR "resource_id" = 'r'"#),
        "{list}"
    );
}

/// Runs `f` with 1 MiB of stack, half of what a worker thread has. An overflow aborts the
/// test process.
fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(f)
        .expect("thread")
        .join()
        .expect("no panic");
}

/// The REST extractor accepts 2000 nodes, which is 500 comparisons, and 8 KiB of text. The
/// terms are short enough for the filter to fit both limits.
#[test]
fn the_longest_rest_filter_needs_little_stack() {
    on_small_stack(|| {
        for (operator, keyword) in [(" or ", " OR "), (" and ", " AND ")] {
            let mut terms = vec!["name eq 'r'"; 499];
            terms.push("type eq 'gts.a~'");
            let filter = terms.join(operator);
            assert!(filter.len() <= MAX_FILTER_LEN, "{} bytes", filter.len());
            let parsed = parse_filter_string(&filter).expect("valid syntax");
            assert!(
                parsed.node_count() <= MAX_NODES,
                "{} nodes",
                parsed.node_count()
            );
            let node = validate_filter::<GroupFilterField>(parsed.as_expr()).expect("valid");
            assert_eq!(filter_bind_count(&node), 500);

            let condition = filter_to_condition::<GroupFilterField, GroupODataMapper>(
                &node,
                GroupFilterField::Type,
            )
            .expect("lowered");
            let sql = Query::select()
                .column(Asterisk)
                .from(GroupEntity)
                .cond_where(condition)
                .to_string(SqliteQueryBuilder);
            assert_eq!(sql.matches(r#""name" = 'r'"#).count(), 499);
            assert_eq!(sql.matches(r#""gts_type_id" IN (SELECT"#).count(), 1);
            assert_eq!(sql.matches(keyword).count(), 499);
        }
    });
}

#[test]
fn bind_count_covers_lists_and_nested_expressions() {
    let parsed = parse_filter_string(
        "not (resource_id in ('a', 'b', 'c') or resource_id eq 'd') and resource_type ne 't'",
    )
    .expect("valid syntax");
    let node = validate_filter::<MembershipFilterField>(parsed.as_expr()).expect("valid");
    assert_eq!(filter_bind_count(&node), 5);
}

/// Of several errors, the first in the text of the filter is the one reported.
#[test]
fn the_first_wrong_operand_is_reported() {
    let parsed = parse_filter_string("id eq 'bad' or tenant_id eq 'bad'").expect("valid syntax");
    let error = validate_filter::<GroupFilterField>(parsed.as_expr()).expect_err("not UUIDs");
    assert!(error.to_string().contains("field id expects"), "{error}");

    let wrong = |op, value| FilterNode::binary(MembershipFilterField::ResourceType, op, value);
    let node = FilterNode::or(vec![
        wrong(FilterOp::Eq, Value::Null),
        wrong(FilterOp::Gt, Value::String("t".into())),
    ]);
    let error = lower(&node).expect_err("both are wrong").to_string();
    assert!(
        error.contains("invalid $filter: field resource_type expects a GTS type path string"),
        "{error}"
    );
}

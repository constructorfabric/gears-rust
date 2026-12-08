use toolkit_odata::filter::{FilterField, FilterNode, FilterOp, ODataValue};
use usage_collector_sdk::UsageRecordFilterField;

use super::{
    SqlBind, SqlCtx, and_conjuncts, record_column, translate_record_filter,
    translate_usage_type_filter, usage_type_column,
};

fn record_node_status_eq_active() -> FilterNode<UsageRecordFilterField> {
    let field = <UsageRecordFilterField as FilterField>::from_name("status").unwrap();
    FilterNode::Binary {
        field,
        op: FilterOp::Eq,
        value: ODataValue::String("active".to_owned()),
    }
}

/// A `status <op> 'active'` binary node, for exercising operator mapping.
fn record_node_status_op(op: FilterOp) -> FilterNode<UsageRecordFilterField> {
    let field = <UsageRecordFilterField as FilterField>::from_name("status").unwrap();
    FilterNode::Binary {
        field,
        op,
        value: ODataValue::String("active".to_owned()),
    }
}

#[test]
fn status_eq_active_yields_parameterised_fragment() {
    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&record_node_status_eq_active(), &mut ctx).unwrap();
    assert_eq!(frag, "status = ?");
    assert_eq!(ctx.binds.len(), 1);
    assert!(matches!(&ctx.binds[0], SqlBind::Str(s) if s == "active"));
}

#[test]
fn in_list_yields_correct_placeholders() {
    let field = <UsageRecordFilterField as FilterField>::from_name("status").unwrap();
    let node: FilterNode<UsageRecordFilterField> = FilterNode::InList {
        field,
        values: vec![
            ODataValue::String("active".to_owned()),
            ODataValue::String("inactive".to_owned()),
        ],
    };

    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "status IN (?, ?)");
    assert_eq!(ctx.binds.len(), 2);
}

/// A one-element `IN` is an equality. The gateway's authorization scope sends
/// `tenant_id in (<one tenant>)` on every request, and only an equality lets
/// `ClickHouse` treat the sorting-key prefix as fixed — which is what makes the
/// list read in key order and stop at its `LIMIT` (measured ~11x fewer rows).
#[test]
fn single_element_in_list_is_emitted_as_an_equality() {
    let field = <UsageRecordFilterField as FilterField>::from_name("tenant_id").unwrap();
    let tenant = uuid::Uuid::from_u128(0xA0);
    let node: FilterNode<UsageRecordFilterField> = FilterNode::InList {
        field,
        values: vec![ODataValue::Uuid(tenant)],
    };

    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&node, &mut ctx).unwrap();
    assert_eq!(
        frag, "tenant_id = ?",
        "one value must not render as `IN (?)`"
    );
    assert_eq!(ctx.binds.len(), 1);
    assert!(matches!(ctx.binds[0], SqlBind::Uuid(u) if u == tenant));
}

/// The equality rewrite keeps the bind's own placeholder shape, so a
/// `DateTime64` value still goes through `fromUnixTimestamp64Micro(?)`.
#[test]
fn single_element_in_list_keeps_the_typed_placeholder() {
    let field = <UsageRecordFilterField as FilterField>::from_name("created_at").unwrap();
    let node: FilterNode<UsageRecordFilterField> = FilterNode::InList {
        field,
        values: vec![ODataValue::DateTime(
            chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        )],
    };

    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "created_at = fromUnixTimestamp64Micro(?)");
    assert_eq!(ctx.binds.len(), 1);
}

#[test]
fn unknown_field_is_rejected() {
    // Build a binary node for a field not in the allowlist.
    // `UsageTypeFilterField` has `gts_id` and `kind`; use `gts_id` against the
    // record translate fn (which only allows record columns).
    use usage_collector_sdk::UsageTypeFilterField;
    let field = <UsageTypeFilterField as FilterField>::from_name("gts_id").unwrap();
    let node = FilterNode::Binary {
        field,
        op: FilterOp::Eq,
        value: ODataValue::String("some-gts-id".to_owned()),
    };
    let mut ctx = SqlCtx::new();
    // usage_type_column accepts "gts_id", but record_column does not.
    let result = super::translate_filter(&node, &mut ctx, record_column);
    assert!(result.is_err());
}

#[test]
fn usage_type_column_accepts_gts_id_and_kind() {
    assert_eq!(usage_type_column("gts_id"), Some("gts_id"));
    assert_eq!(usage_type_column("kind"), Some("kind"));
    assert_eq!(usage_type_column("unknown"), None);
}

#[test]
fn composite_and_yields_parenthesised_and() {
    let a = record_node_status_eq_active();
    let b = record_node_status_eq_active();
    let node = FilterNode::Composite {
        op: FilterOp::And,
        children: vec![a, b],
    };
    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "(status = ? AND status = ?)");
    assert_eq!(ctx.binds.len(), 2);
}

// ── Operator mapping ─────────────────────────────────────────────────────────

/// Every comparison operator maps to its SQL spelling, and the value is always
/// a `?` bind rather than interpolated text.
#[test]
fn every_comparison_operator_maps_to_its_sql_spelling() {
    for (op, sql) in [
        (FilterOp::Eq, "="),
        (FilterOp::Ne, "<>"),
        (FilterOp::Gt, ">"),
        (FilterOp::Ge, ">="),
        (FilterOp::Lt, "<"),
        (FilterOp::Le, "<="),
    ] {
        let mut ctx = SqlCtx::new();
        let frag = translate_record_filter(&record_node_status_op(op), &mut ctx).unwrap();
        assert_eq!(frag, format!("status {sql} ?"), "op = {op:?}");
        assert_eq!(ctx.binds.len(), 1, "op = {op:?} binds its value");
    }
}

/// The set and composite operators are handled structurally (`InList` /
/// `Composite`) and never arrive in a `Binary` node — reaching `op_sql` with
/// one is a translation error, never a silently-dropped predicate.
#[test]
fn structural_operators_are_rejected_by_binary_translation() {
    for op in [FilterOp::In, FilterOp::And, FilterOp::Or] {
        let mut ctx = SqlCtx::new();
        let err = translate_record_filter(&record_node_status_op(op), &mut ctx)
            .expect_err("structural operator must not translate as a binary comparison");
        assert!(
            err.contains("unsupported operator"),
            "op = {op:?} must report an unsupported operator, got: {err}"
        );
    }
}

// ── Text functions ───────────────────────────────────────────────────────────

/// A `<op>(resource_id, 'vm-')` binary node.
fn record_node_resource_id_text(op: FilterOp, needle: &str) -> FilterNode<UsageRecordFilterField> {
    FilterNode::Binary {
        field: field("resource_id"),
        op,
        value: ODataValue::String(needle.to_owned()),
    }
}

/// On a `String` column each text function becomes its `ClickHouse` function
/// with the needle as the one bind, so no caller text reaches the SQL.
#[test]
fn text_functions_on_a_string_column_bind_the_needle() {
    for (op, sql) in [
        (FilterOp::StartsWith, "startsWith(resource_id, ?)"),
        (FilterOp::EndsWith, "endsWith(resource_id, ?)"),
        (FilterOp::Contains, "position(resource_id, ?) > 0"),
    ] {
        let mut ctx = SqlCtx::new();
        let frag =
            translate_record_filter(&record_node_resource_id_text(op, "vm-"), &mut ctx).unwrap();
        assert_eq!(frag, sql, "op = {op:?}");
        assert_eq!(ctx.binds.len(), 1, "op = {op:?} binds its needle once");
        assert!(
            matches!(&ctx.binds[0], SqlBind::Str(s) if s == "vm-"),
            "op = {op:?} binds the needle verbatim"
        );
    }
}

/// `%` and `_` are ordinary characters: the functions are substring tests, not
/// `LIKE`, so the needle is bound as-is and nothing is escaped.
#[test]
fn text_function_needle_with_like_metacharacters_is_bound_verbatim() {
    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(
        &record_node_resource_id_text(FilterOp::Contains, "100%_x"),
        &mut ctx,
    )
    .unwrap();
    assert_eq!(frag, "position(resource_id, ?) > 0");
    assert!(matches!(&ctx.binds[0], SqlBind::Str(s) if s == "100%_x"));
}

/// A nullable `String` column gets the same function: an absent value yields
/// `NULL`, which excludes the row, exactly as `<>` does. No special casing.
#[test]
fn text_function_on_a_nullable_string_column_translates_plainly() {
    let node = FilterNode::Binary {
        field: field("subject_id"),
        op: FilterOp::StartsWith,
        value: ODataValue::String("user-".to_owned()),
    };
    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "startsWith(subject_id, ?)");
    assert_eq!(ctx.binds.len(), 1);
}

/// The catalog translator serves the text functions on `gts_id` the same way.
#[test]
fn text_function_on_the_catalog_gts_id_translates() {
    use usage_collector_sdk::UsageTypeFilterField;

    let node = FilterNode::Binary {
        field: <UsageTypeFilterField as FilterField>::from_name("gts_id").unwrap(),
        op: FilterOp::StartsWith,
        value: ODataValue::String("gts.cf".to_owned()),
    };
    let mut ctx = SqlCtx::new();
    let frag = translate_usage_type_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "startsWith(gts_id, ?)");
    assert!(matches!(&ctx.binds[0], SqlBind::Str(s) if s == "gts.cf"));
}

/// The parser only ever pairs a text function with a string literal, but the
/// translator does not rely on that: any other value is refused rather than
/// bound into a function that cannot take it.
#[test]
fn text_function_with_a_non_string_value_is_rejected() {
    let node = FilterNode::Binary {
        field: field("resource_id"),
        op: FilterOp::StartsWith,
        value: ODataValue::Bool(true),
    };
    let mut ctx = SqlCtx::new();
    let err = translate_record_filter(&node, &mut ctx).expect_err("a bool is not a needle");
    assert!(
        err.contains("requires a string value"),
        "expected a value-type rejection, got: {err}"
    );
    assert!(ctx.binds.is_empty(), "nothing is bound on rejection");
}

/// `ClickHouse` refuses `startsWith` / `endsWith` / `position` on an `Enum8`
/// column, so on `status` the function is evaluated over the value set at
/// translation time and the matches become the equality / `IN` the column
/// already serves — one bind per matched value, none of them caller text.
#[test]
fn text_function_on_an_enum_column_resolves_to_equality_or_in() {
    /// (operator, needle, expected fragment, expected binds)
    type Case = (
        FilterOp,
        &'static str,
        &'static str,
        &'static [&'static str],
    );
    let cases: [Case; 5] = [
        // one match → equality
        (FilterOp::StartsWith, "in", "status = ?", &["inactive"]),
        (
            FilterOp::EndsWith,
            "active",
            "status IN (?, ?)",
            &["active", "inactive"],
        ),
        // `active` is a substring of `inactive` too
        (
            FilterOp::Contains,
            "active",
            "status IN (?, ?)",
            &["active", "inactive"],
        ),
        // no match → constant false, nothing bound
        (FilterOp::StartsWith, "zzz", "0", &[]),
        // empty needle matches every value
        (
            FilterOp::StartsWith,
            "",
            "status IN (?, ?)",
            &["active", "inactive"],
        ),
    ];
    for (op, needle, sql, binds) in cases {
        let node = FilterNode::Binary {
            field: field("status"),
            op,
            value: ODataValue::String(needle.to_owned()),
        };
        let mut ctx = SqlCtx::new();
        let frag = translate_record_filter(&node, &mut ctx).unwrap();
        assert_eq!(frag, sql, "op = {op:?}, needle = {needle:?}");
        let bound: Vec<&str> = ctx
            .binds
            .iter()
            .map(|b| match b {
                SqlBind::Str(s) => s.as_str(),
                other => panic!("enum resolution binds strings only, got {other:?}"),
            })
            .collect();
        assert_eq!(bound, binds, "op = {op:?}, needle = {needle:?}");
    }
}

/// The same resolution on the catalog's `kind` column.
#[test]
fn text_function_on_the_catalog_kind_column_resolves_against_its_values() {
    use usage_collector_sdk::UsageTypeFilterField;

    let node = FilterNode::Binary {
        field: <UsageTypeFilterField as FilterField>::from_name("kind").unwrap(),
        op: FilterOp::StartsWith,
        value: ODataValue::String("c".to_owned()),
    };
    let mut ctx = SqlCtx::new();
    let frag = translate_usage_type_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "kind = ?");
    assert!(matches!(&ctx.binds[0], SqlBind::Str(s) if s == "counter"));
}

/// A text function on an enum column still composes under `NOT` and inside a
/// conjunction: `NOT (0)` and `… AND 0` are valid `ClickHouse`.
#[test]
fn enum_resolution_composes_under_not_and_and() {
    let unmatched = FilterNode::Binary {
        field: field("status"),
        op: FilterOp::StartsWith,
        value: ODataValue::String("zzz".to_owned()),
    };
    let node = FilterNode::and(vec![
        record_node_status_eq_active(),
        FilterNode::Not(Box::new(unmatched)),
    ]);
    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "(status = ? AND NOT (0))");
    assert_eq!(ctx.binds.len(), 1);
}

/// The names a `ClickHouse` `Enum8('a' = 1, 'b' = 2)` type declares, in order.
fn enum8_names(ty: &str) -> Vec<&str> {
    let inner = ty
        .strip_prefix("Enum8(")
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("not an Enum8 type: {ty}"));
    inner
        .split(',')
        .map(|member| {
            let name = member.trim().split('=').next().unwrap().trim();
            name.strip_prefix('\'')
                .and_then(|n| n.strip_suffix('\''))
                .unwrap_or_else(|| panic!("unquoted Enum8 member {member:?} in {ty}"))
        })
        .collect()
}

/// The value sets the translator resolves text functions against are the
/// `Enum8` declarations in the DDL: a value added to the column without being
/// added here would silently never match a text function.
#[test]
fn enum_value_sets_match_the_ddl_column_types() {
    use crate::infra::storage::migrator::m0001_init::{KIND_COLUMN_TYPE, STATUS_COLUMN_TYPE};

    assert_eq!(enum8_names(STATUS_COLUMN_TYPE), super::STATUS_VALUES);
    assert_eq!(enum8_names(KIND_COLUMN_TYPE), super::KIND_VALUES);
}

// ── usage_type translation ───────────────────────────────────────────────────

/// The catalog translator resolves identifiers through `usage_type_column`, so a
/// catalog field translates here even though it is not a record column.
#[test]
fn usage_type_filter_translates_catalog_fields() {
    use usage_collector_sdk::UsageTypeFilterField;

    let field = <UsageTypeFilterField as FilterField>::from_name("kind").unwrap();
    let node = FilterNode::Binary {
        field,
        op: FilterOp::Eq,
        value: ODataValue::String("counter".to_owned()),
    };

    let mut ctx = SqlCtx::new();
    let frag = translate_usage_type_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "kind = ?");
    assert!(matches!(&ctx.binds[0], SqlBind::Str(s) if s == "counter"));
}

/// A record-only field is not on the catalog allowlist, so it can never reach
/// the catalog SQL string.
#[test]
fn usage_type_filter_rejects_record_only_field() {
    let field = <UsageRecordFilterField as FilterField>::from_name("tenant_id").unwrap();
    let node = FilterNode::Binary {
        field,
        op: FilterOp::Eq,
        value: ODataValue::String("whatever".to_owned()),
    };

    let mut ctx = SqlCtx::new();
    let err = translate_usage_type_filter(&node, &mut ctx)
        .expect_err("tenant_id is not a catalog column");
    assert!(
        err.contains("field not allowlisted"),
        "expected an allowlist rejection, got: {err}"
    );
}

// ── Structural edge cases ────────────────────────────────────────────────────

/// An empty `IN ()` is not valid SQL, so it is rejected rather than emitted.
#[test]
fn empty_in_list_is_rejected() {
    let field = <UsageRecordFilterField as FilterField>::from_name("status").unwrap();
    let node: FilterNode<UsageRecordFilterField> = FilterNode::InList {
        field,
        values: Vec::new(),
    };

    let mut ctx = SqlCtx::new();
    let err = translate_record_filter(&node, &mut ctx).expect_err("empty IN list must be rejected");
    assert!(
        err.contains("IN list must not be empty"),
        "unexpected error: {err}"
    );
    assert!(ctx.binds.is_empty(), "a rejected node pushes no binds");
}

#[test]
fn composite_or_joins_children_with_or() {
    let node = FilterNode::Composite {
        op: FilterOp::Or,
        children: vec![
            record_node_status_eq_active(),
            record_node_status_op(FilterOp::Ne),
        ],
    };
    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "(status = ? OR status <> ?)");
    assert_eq!(ctx.binds.len(), 2);
}

/// A composite carrying a comparison operator is malformed input; only
/// `And`/`Or` can join children.
#[test]
fn composite_with_comparison_operator_is_rejected() {
    let node = FilterNode::Composite {
        op: FilterOp::Eq,
        children: vec![record_node_status_eq_active()],
    };
    let mut ctx = SqlCtx::new();
    let err = translate_record_filter(&node, &mut ctx)
        .expect_err("a comparison operator cannot join composite children");
    assert!(
        err.contains("invalid composite operator"),
        "unexpected error: {err}"
    );
}

#[test]
fn not_wraps_inner_fragment() {
    let node = FilterNode::Not(Box::new(record_node_status_eq_active()));
    let mut ctx = SqlCtx::new();
    let frag = translate_record_filter(&node, &mut ctx).unwrap();
    assert_eq!(frag, "NOT (status = ?)");
    assert_eq!(
        ctx.binds.len(),
        1,
        "the negated child still binds its value"
    );
}

#[test]
fn default_ctx_starts_empty() {
    let ctx = SqlCtx::default();
    assert!(ctx.binds.is_empty());
}

// ── and_conjuncts ────────────────────────────────────────────────────────────

/// A record filter field by name.
fn field(name: &str) -> UsageRecordFilterField {
    UsageRecordFilterField::from_name(name).expect("field must be on the record filter schema")
}

/// `<name> eq 'x'` — the value is irrelevant to the flattening.
fn eq(name: &str) -> FilterNode<UsageRecordFilterField> {
    FilterNode::binary(
        field(name),
        FilterOp::Eq,
        ODataValue::String("x".to_owned()),
    )
}

/// The field each conjunct names, or a marker for a subtree kept whole.
fn names(nodes: &[&FilterNode<UsageRecordFilterField>]) -> Vec<&'static str> {
    nodes
        .iter()
        .map(|node| match node {
            FilterNode::Binary { field, .. } | FilterNode::InList { field, .. } => field.name(),
            FilterNode::Composite { .. } => "<composite>",
            FilterNode::Not(_) => "<not>",
        })
        .collect()
}

/// The shape the gateway actually sends: the authorization scope, the
/// `[from, to)` window and a status filter, all as top-level conjuncts. Each
/// becomes its own `WHERE` clause in the caller's order.
#[test]
fn gateway_filter_is_flattened_into_its_conjuncts_in_order() {
    let node = FilterNode::and(vec![
        eq("tenant_id"),
        FilterNode::binary(
            field("created_at"),
            FilterOp::Ge,
            ODataValue::String("2026-01-01T00:00:00Z".to_owned()),
        ),
        FilterNode::binary(
            field("created_at"),
            FilterOp::Lt,
            ODataValue::String("2026-02-01T00:00:00Z".to_owned()),
        ),
        eq("status"),
    ]);
    assert_eq!(
        names(&and_conjuncts(&node)),
        vec!["tenant_id", "created_at", "created_at", "status"]
    );
}

#[test]
fn nested_and_spine_is_flattened() {
    let node = FilterNode::and(vec![
        eq("tenant_id"),
        FilterNode::and(vec![eq("resource_id"), FilterNode::and(vec![eq("status")])]),
    ]);
    assert_eq!(
        names(&and_conjuncts(&node)),
        vec!["tenant_id", "resource_id", "status"]
    );
}

/// `OR` and `NOT` are not conjunctions: they stay whole, so `AND`-joining the
/// conjuncts is exactly the caller's filter.
#[test]
fn or_and_not_subtrees_stay_whole() {
    let node = FilterNode::and(vec![
        FilterNode::or(vec![eq("status"), eq("resource_id")]),
        FilterNode::not(eq("tenant_id")),
    ]);
    assert_eq!(names(&and_conjuncts(&node)), vec!["<composite>", "<not>"]);

    let bare_or = FilterNode::or(vec![eq("tenant_id"), eq("resource_id")]);
    assert_eq!(names(&and_conjuncts(&bare_or)), vec!["<composite>"]);
}

/// An empty `AND` spine yields no conjuncts at all, so a caller emits no clause
/// for it. Translating it whole would render a bare `()`, which `ClickHouse`
/// rejects as a syntax error.
#[test]
fn empty_and_yields_no_conjuncts() {
    let node: FilterNode<UsageRecordFilterField> = FilterNode::and(Vec::new());
    assert!(and_conjuncts(&node).is_empty());
}

#[test]
fn empty_authorization_set_preserves_live_or_branch_and_bind_order() {
    use toolkit_odata::{ast, filter::convert_expr_to_filter_node};
    let tenant = uuid::Uuid::from_u128(42);
    let tenant_eq = |id| {
        ast::Expr::Compare(
            Box::new(ast::Expr::Identifier("tenant_id".into())),
            ast::CompareOperator::Eq,
            Box::new(ast::Expr::Value(ast::Value::Uuid(id))),
        )
    };
    let eq = tenant_eq(uuid::Uuid::nil());
    let contradiction = eq.clone().and(ast::Expr::Not(Box::new(eq)));
    for with_alternative in [false, true] {
        let expr = if with_alternative {
            contradiction.clone().or(tenant_eq(tenant))
        } else {
            contradiction.clone()
        };
        let node = convert_expr_to_filter_node::<UsageRecordFilterField>(&expr).unwrap();
        let mut ctx = SqlCtx::new();
        let sql = translate_record_filter(&node, &mut ctx).unwrap();
        let expected = if with_alternative {
            "((tenant_id = ? AND NOT (tenant_id = ?)) OR tenant_id = ?)"
        } else {
            "(tenant_id = ? AND NOT (tenant_id = ?))"
        };
        assert_eq!(sql, expected);
        let ids: Vec<_> = ctx
            .binds
            .iter()
            .map(|bind| match bind {
                SqlBind::Uuid(id) => *id,
                other => panic!("expected UUID bind, got {other:?}"),
            })
            .collect();
        let mut expected_ids = vec![uuid::Uuid::nil(), uuid::Uuid::nil()];
        if with_alternative {
            expected_ids.push(tenant);
        }
        assert_eq!(ids, expected_ids);
    }
}

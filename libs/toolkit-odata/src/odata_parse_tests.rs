use crate::odata_filters::CompareOperator::{self, *};
use crate::odata_filters::{Expr, Value, parse_str};
use crate::odata_parse::{MAX_LOGICAL_OPERATORS, MAX_NESTING};
use bigdecimal::BigDecimal;
use std::str::FromStr;

#[test]
fn null_value() {
    let filter = "CompanyName ne null";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Compare(
            Expr::Identifier("CompanyName".to_owned()).into(),
            NotEqual,
            Expr::Value(Value::Null).into()
        )
    );
}

#[test]
fn boolean_value() {
    let filter = "isActive eq false and not isBlocked eq true";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Compare(
                Expr::Identifier("isActive".to_owned()).into(),
                Equal,
                Expr::Value(Value::Bool(false)).into()
            )
            .into(),
            Expr::Not(
                Expr::Compare(
                    Expr::Identifier("isBlocked".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Bool(true)).into()
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn uuid_value() {
    let filter = [
        "AuthorId eq d1fdd9d1-8c73-4eb9-a341-3505d4efad78",
        "and PackageId ne C0BD12F1-9CAD-4081-977A-04B5AF7EDA0E",
    ]
    .join(" ");
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Compare(
                Expr::Identifier("AuthorId".to_owned()).into(),
                Equal,
                Expr::Value(Value::Uuid(uuid::uuid!(
                    "d1fdd9d1-8c73-4eb9-a341-3505d4efad78"
                )))
                .into()
            )
            .into(),
            Expr::Compare(
                Expr::Identifier("PackageId".to_owned()).into(),
                NotEqual,
                Expr::Value(Value::Uuid(uuid::uuid!(
                    "c0bd12f1-9cad-4081-977a-04b5af7eda0e"
                )))
                .into()
            )
            .into()
        )
    );
}

#[test]
fn number_value() {
    let filter = "price lt 99.99 and code in (11, 27, 42)";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Compare(
                Expr::Identifier("price".to_owned()).into(),
                LessThan,
                Expr::Value(Value::Number(BigDecimal::from_str("99.99").unwrap())).into()
            )
            .into(),
            Expr::In(
                Expr::Identifier("code".to_owned()).into(),
                vec![
                    Expr::Value(Value::Number(11.into())),
                    Expr::Value(Value::Number(27.into())),
                    Expr::Value(Value::Number(42.into())),
                ]
            )
            .into()
        )
    );
}

#[test]
fn signed_number_value() {
    let filter = "temperature gt -10 and offset eq +5 and delta lt -3.14";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::And(
                Expr::Compare(
                    Expr::Identifier("temperature".to_owned()).into(),
                    GreaterThan,
                    Expr::Value(Value::Number(BigDecimal::from_str("-10").unwrap())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("offset".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Number(BigDecimal::from_str("+5").unwrap())).into()
                )
                .into()
            )
            .into(),
            Expr::Compare(
                Expr::Identifier("delta".to_owned()).into(),
                LessThan,
                Expr::Value(Value::Number(BigDecimal::from_str("-3.14").unwrap())).into()
            )
            .into()
        )
    );
}

#[test]
fn date_value() {
    let filter = "birthdate eq 2024-06-24";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Compare(
            Expr::Identifier("birthdate".to_owned()).into(),
            Equal,
            Expr::Value(Value::Date("2024-06-24".parse().unwrap())).into()
        )
    );
}

#[test]
fn time_value() {
    let filter = "(startTime lt 14:30:00 or pauseTime ge 13:00) and endTime le 8:00:00.001002003";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Or(
                Expr::Compare(
                    Expr::Identifier("startTime".to_owned()).into(),
                    CompareOperator::LessThan,
                    Expr::Value(Value::Time("14:30:00".parse().unwrap())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("pauseTime".to_owned()).into(),
                    CompareOperator::GreaterOrEqual,
                    Expr::Value(Value::Time("13:00:00".parse().unwrap())).into()
                )
                .into()
            )
            .into(),
            Expr::Compare(
                Expr::Identifier("endTime".to_owned()).into(),
                CompareOperator::LessOrEqual,
                Expr::Value(Value::Time("08:00:00.001002003".parse().unwrap())).into()
            )
            .into()
        )
    );
}

#[test]
fn datetime_value() {
    let filter = [
        "   AT eq 2024-06-24T12:34:56Z",
        "or AT gt 2024-06-24T12:34:56+02",
        "or AT lt 2024-06-24T12:34:56EST",
    ]
    .join(" ");
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Or(
            Expr::Or(
                Expr::Compare(
                    Expr::Identifier("AT".to_owned()).into(),
                    CompareOperator::Equal,
                    Expr::Value(Value::DateTime("2024-06-24T12:34:56Z".parse().unwrap())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("AT".to_owned()).into(),
                    CompareOperator::GreaterThan,
                    Expr::Value(Value::DateTime("2024-06-24T10:34:56Z".parse().unwrap())).into()
                )
                .into()
            )
            .into(),
            Expr::Compare(
                Expr::Identifier("AT".to_owned()).into(),
                CompareOperator::LessThan,
                Expr::Value(Value::DateTime("2024-06-24T17:34:56Z".parse().unwrap())).into()
            )
            .into()
        )
    );
}

#[test]
fn string_value() {
    let filter = "Name in ('Ada', 'Joey')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::In(
            Expr::Identifier("Name".to_owned()).into(),
            vec![
                Expr::Value(Value::String("Ada".to_owned())),
                Expr::Value(Value::String("Joey".to_owned())),
            ],
        )
    );
}

#[test]
fn escaped_string_comparison() {
    let filter = "name eq '\u{03A9} S''mores'";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Compare(
            Expr::Identifier("name".to_owned()).into(),
            Equal,
            Expr::Value(Value::String(String::from("\u{3a9} S'mores"))).into()
        )
    );
}

#[test]
fn or_grouping() {
    let filter = "name eq 'John' or isActive eq true";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Or(
            Expr::Compare(
                Expr::Identifier("name".to_owned()).into(),
                Equal,
                Expr::Value(Value::String("John".to_owned())).into()
            )
            .into(),
            Expr::Compare(
                Expr::Identifier("isActive".to_owned()).into(),
                Equal,
                Expr::Value(Value::Bool(true)).into()
            )
            .into()
        )
    );
}

#[test]
fn and_grouping() {
    let filter = "name eq 'John' and isActive eq true";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Compare(
                Expr::Identifier("name".to_owned()).into(),
                Equal,
                Expr::Value(Value::String("John".to_owned())).into()
            )
            .into(),
            Expr::Compare(
                Expr::Identifier("isActive".to_owned()).into(),
                Equal,
                Expr::Value(Value::Bool(true)).into()
            )
            .into()
        )
    );
}

#[test]
fn not_grouping() {
    let filter = "not (name eq 'John')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Not(
            Expr::Compare(
                Expr::Identifier("name".to_owned()).into(),
                Equal,
                Expr::Value(Value::String("John".to_owned())).into()
            )
            .into()
        )
    );
}

#[test]
fn complex_and_or_grouping() {
    let filter = "(name eq 'John' and isActive eq true) or age gt 30";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Or(
            Expr::And(
                Expr::Compare(
                    Expr::Identifier("name".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::String("John".to_owned())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("isActive".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Bool(true)).into()
                )
                .into()
            )
            .into(),
            Expr::Compare(
                Expr::Identifier("age".to_owned()).into(),
                GreaterThan,
                Expr::Value(Value::Number(BigDecimal::from_str("30").unwrap())).into()
            )
            .into()
        )
    );
}

#[test]
fn nested_grouping() {
    let filter = "((name eq 'John' and isActive eq true) or (age gt 30 and age lt 50))";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Or(
            Expr::And(
                Expr::Compare(
                    Expr::Identifier("name".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::String("John".to_owned())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("isActive".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Bool(true)).into()
                )
                .into()
            )
            .into(),
            Expr::And(
                Expr::Compare(
                    Expr::Identifier("age".to_owned()).into(),
                    GreaterThan,
                    Expr::Value(Value::Number(BigDecimal::from_str("30").unwrap())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("age".to_owned()).into(),
                    LessThan,
                    Expr::Value(Value::Number(BigDecimal::from_str("50").unwrap())).into()
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn function_call_endswith() {
    let filter = "endswith(name, 'Smith')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Function(
            "endswith".to_owned(),
            vec![
                Expr::Identifier("name".to_owned()),
                Expr::Value(Value::String("Smith".to_owned()))
            ]
        )
    );
}

#[test]
fn function_call_complex() {
    let filter = "concat(concat(city, ', '), country) eq 'Berlin, Germany'";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Compare(
            Expr::Function(
                "concat".to_owned(),
                vec![
                    Expr::Function(
                        "concat".to_owned(),
                        vec![
                            Expr::Identifier("city".to_owned()),
                            Expr::Value(Value::String(", ".to_owned()))
                        ]
                    ),
                    Expr::Identifier("country".to_owned())
                ]
            )
            .into(),
            Equal,
            Expr::Value(Value::String("Berlin, Germany".to_owned())).into()
        )
    );
}

#[test]
fn in_operator() {
    let filter = "name in ('John', 'Jane', 'Doe')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::In(
            Expr::Identifier("name".to_owned()).into(),
            vec![
                Expr::Value(Value::String("John".to_owned())),
                Expr::Value(Value::String("Jane".to_owned())),
                Expr::Value(Value::String("Doe".to_owned()))
            ]
        )
    );
}

#[test]
fn nested_not() {
    let filter = "not (not (isActive eq false))";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Not(
            Expr::Not(
                Expr::Compare(
                    Expr::Identifier("isActive".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Bool(false)).into()
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn complex_nested() {
    let filter = "((name eq 'John' and isActive eq true) or (age gt 30 and age lt 50)) and (city eq 'Berlin' or city eq 'Paris')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Or(
                Expr::And(
                    Expr::Compare(
                        Expr::Identifier("name".to_owned()).into(),
                        Equal,
                        Expr::Value(Value::String("John".to_owned())).into()
                    )
                    .into(),
                    Expr::Compare(
                        Expr::Identifier("isActive".to_owned()).into(),
                        Equal,
                        Expr::Value(Value::Bool(true)).into()
                    )
                    .into()
                )
                .into(),
                Expr::And(
                    Expr::Compare(
                        Expr::Identifier("age".to_owned()).into(),
                        GreaterThan,
                        Expr::Value(Value::Number(BigDecimal::from_str("30").unwrap())).into()
                    )
                    .into(),
                    Expr::Compare(
                        Expr::Identifier("age".to_owned()).into(),
                        LessThan,
                        Expr::Value(Value::Number(BigDecimal::from_str("50").unwrap())).into()
                    )
                    .into()
                )
                .into()
            )
            .into(),
            Expr::Or(
                Expr::Compare(
                    Expr::Identifier("city".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::String("Berlin".to_owned())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("city".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::String("Paris".to_owned())).into()
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn function_and_comparison() {
    let filter = "substring(name, 1, 3) eq 'Joh'";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Compare(
            Expr::Function(
                "substring".to_owned(),
                vec![
                    Expr::Identifier("name".to_owned()),
                    Expr::Value(Value::Number(BigDecimal::from_str("1").unwrap())),
                    Expr::Value(Value::Number(BigDecimal::from_str("3").unwrap()))
                ]
            )
            .into(),
            Equal,
            Expr::Value(Value::String("Joh".to_owned())).into()
        )
    );
}

#[test]
fn nested_function_calls() {
    let filter = "concat(substring(name, 1, 3), ' Doe') eq 'Joh Doe'";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Compare(
            Expr::Function(
                "concat".to_owned(),
                vec![
                    Expr::Function(
                        "substring".to_owned(),
                        vec![
                            Expr::Identifier("name".to_owned()),
                            Expr::Value(Value::Number(BigDecimal::from_str("1").unwrap())),
                            Expr::Value(Value::Number(BigDecimal::from_str("3").unwrap()))
                        ]
                    ),
                    Expr::Value(Value::String(" Doe".to_owned()))
                ]
            )
            .into(),
            Equal,
            Expr::Value(Value::String("Joh Doe".to_owned())).into()
        )
    );
}

#[test]
fn not_and_function() {
    let filter = "not endswith(name, 'Smith')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Not(
            Expr::Function(
                "endswith".to_owned(),
                vec![
                    Expr::Identifier("name".to_owned()),
                    Expr::Value(Value::String("Smith".to_owned()))
                ]
            )
            .into()
        )
    );
}

#[test]
fn mixed_operators() {
    let filter = "price gt 50.0 and (name eq 'John' or endswith(name, 'Doe'))";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Compare(
                Expr::Identifier("price".to_owned()).into(),
                GreaterThan,
                Expr::Value(Value::Number(BigDecimal::from_str("50.0").unwrap())).into()
            )
            .into(),
            Expr::Or(
                Expr::Compare(
                    Expr::Identifier("name".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::String("John".to_owned())).into()
                )
                .into(),
                Expr::Function(
                    "endswith".to_owned(),
                    vec![
                        Expr::Identifier("name".to_owned()),
                        Expr::Value(Value::String("Doe".to_owned()))
                    ]
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn not_in_operator() {
    let filter = "not name in ('John', 'Jane', 'Doe')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Not(
            Expr::In(
                Expr::Identifier("name".to_owned()).into(),
                vec![
                    Expr::Value(Value::String("John".to_owned())),
                    Expr::Value(Value::String("Jane".to_owned())),
                    Expr::Value(Value::String("Doe".to_owned()))
                ]
            )
            .into()
        )
    );
}

#[test]
fn nested_comparisons() {
    let filter =
        "((price gt 50.0 and price lt 100.0) or (discount eq 10.0 and isAvailable eq true))";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Or(
            Expr::And(
                Expr::Compare(
                    Expr::Identifier("price".to_owned()).into(),
                    GreaterThan,
                    Expr::Value(Value::Number(BigDecimal::from_str("50.0").unwrap())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("price".to_owned()).into(),
                    LessThan,
                    Expr::Value(Value::Number(BigDecimal::from_str("100.0").unwrap())).into()
                )
                .into()
            )
            .into(),
            Expr::And(
                Expr::Compare(
                    Expr::Identifier("discount".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Number(BigDecimal::from_str("10.0").unwrap())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("isAvailable".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Bool(true)).into()
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn multiple_functions() {
    let filter = "startswith(name, 'J') and length(name) gt 3";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Function(
                "startswith".to_owned(),
                vec![
                    Expr::Identifier("name".to_owned()),
                    Expr::Value(Value::String("J".to_owned()))
                ]
            )
            .into(),
            Expr::Compare(
                Expr::Function(
                    "length".to_owned(),
                    vec![Expr::Identifier("name".to_owned())]
                )
                .into(),
                GreaterThan,
                Expr::Value(Value::Number(BigDecimal::from_str("3").unwrap())).into()
            )
            .into()
        )
    );
}

#[test]
fn boolean_function() {
    let filter = "isActive eq true and not contains(name, 'Admin')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Compare(
                Expr::Identifier("isActive".to_owned()).into(),
                Equal,
                Expr::Value(Value::Bool(true)).into()
            )
            .into(),
            Expr::Not(
                Expr::Function(
                    "contains".to_owned(),
                    vec![
                        Expr::Identifier("name".to_owned()),
                        Expr::Value(Value::String("Admin".to_owned()))
                    ]
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn nested_and_or_not() {
    let filter =
        "not ((price gt 50.0 or price lt 30.0) and not (discount eq 5.0 or discount eq 10.0))";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Not(
            Expr::And(
                Expr::Or(
                    Expr::Compare(
                        Expr::Identifier("price".to_owned()).into(),
                        GreaterThan,
                        Expr::Value(Value::Number(BigDecimal::from_str("50.0").unwrap())).into()
                    )
                    .into(),
                    Expr::Compare(
                        Expr::Identifier("price".to_owned()).into(),
                        LessThan,
                        Expr::Value(Value::Number(BigDecimal::from_str("30.0").unwrap())).into()
                    )
                    .into()
                )
                .into(),
                Expr::Not(
                    Expr::Or(
                        Expr::Compare(
                            Expr::Identifier("discount".to_owned()).into(),
                            Equal,
                            Expr::Value(Value::Number(BigDecimal::from_str("5.0").unwrap())).into()
                        )
                        .into(),
                        Expr::Compare(
                            Expr::Identifier("discount".to_owned()).into(),
                            Equal,
                            Expr::Value(Value::Number(BigDecimal::from_str("10.0").unwrap()))
                                .into()
                        )
                        .into()
                    )
                    .into()
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn multiple_nested_functions() {
    let filter = "concat(concat(city, ', '), country) eq 'Berlin, Germany' and contains(description, 'sample')";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::And(
            Expr::Compare(
                Expr::Function(
                    "concat".to_owned(),
                    vec![
                        Expr::Function(
                            "concat".to_owned(),
                            vec![
                                Expr::Identifier("city".to_owned()),
                                Expr::Value(Value::String(", ".to_owned()))
                            ]
                        ),
                        Expr::Identifier("country".to_owned())
                    ]
                )
                .into(),
                Equal,
                Expr::Value(Value::String("Berlin, Germany".to_owned())).into()
            )
            .into(),
            Expr::Function(
                "contains".to_owned(),
                vec![
                    Expr::Identifier("description".to_owned()),
                    Expr::Value(Value::String("sample".to_owned()))
                ]
            )
            .into()
        )
    );
}

#[test]
fn and_binds_tighter_than_or() {
    let filter = "aa eq 1 and bb eq 2 or cc eq 3";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Or(
            Expr::And(
                Expr::Compare(
                    Expr::Identifier("aa".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Number(BigDecimal::from_str("1").unwrap())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("bb".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Number(BigDecimal::from_str("2").unwrap())).into()
                )
                .into()
            )
            .into(),
            Expr::Compare(
                Expr::Identifier("cc".to_owned()).into(),
                Equal,
                Expr::Value(Value::Number(BigDecimal::from_str("3").unwrap())).into()
            )
            .into()
        )
    );
}

#[test]
fn or_does_not_capture_and_rhs() {
    let filter = "aa eq 1 or bb eq 2 and cc eq 3";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Or(
            Expr::Compare(
                Expr::Identifier("aa".to_owned()).into(),
                Equal,
                Expr::Value(Value::Number(BigDecimal::from_str("1").unwrap())).into()
            )
            .into(),
            Expr::And(
                Expr::Compare(
                    Expr::Identifier("bb".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Number(BigDecimal::from_str("2").unwrap())).into()
                )
                .into(),
                Expr::Compare(
                    Expr::Identifier("cc".to_owned()).into(),
                    Equal,
                    Expr::Value(Value::Number(BigDecimal::from_str("3").unwrap())).into()
                )
                .into()
            )
            .into()
        )
    );
}

#[test]
fn single_char_identifier() {
    let filter = "x eq 1";
    let result = parse_str(filter).expect("valid filter tree");

    assert_eq!(
        result,
        Expr::Compare(
            Expr::Identifier("x".to_owned()).into(),
            Equal,
            Expr::Value(Value::Number(BigDecimal::from_str("1").unwrap())).into()
        )
    );
}

#[test]
fn deeply_nested_unmatched_parens_does_not_hang() {
    // Pathological input: unmatched parentheses must fail fast, not consume
    // exponential memory/time due to backtracking.
    let result = parse_str("((((EAEAEAE(((EAEA((AE(((EAEAEEE");
    assert!(result.is_err());
}

#[test]
fn datetime_rejects_nonexistent_dst_spring_forward() {
    use crate::odata_filters::ParseError;

    // 2024-03-10 02:30 does not exist in America/New_York (clocks spring forward
    // from 02:00 to 03:00), so .earliest() returns None → ParsingDateTime.
    let filter = "AT eq 2024-03-10T02:30:00America/New_York";
    let err = parse_str(filter).unwrap_err();
    assert_eq!(err, ParseError::ParsingDateTime);
}

#[test]
fn parse_error_preserves_position_info() {
    use crate::odata_filters::ParseError;

    let result = parse_str("name eq AND broken");
    let err = result.unwrap_err();

    // Must be Parsing(String) with position detail, not a bare unit variant
    match &err {
        ParseError::Parsing(msg) => {
            assert!(
                msg.contains("error at") && msg.contains("expected"),
                "PEG error should contain position and expectation info, got: {msg}"
            );
        }
        other => panic!("expected ParseError::Parsing(String), got: {other:?}"),
    }
}

#[test]
fn odata_navigation_path_identifier() {
    // OData 4.0 navigation property paths use `/` (e.g., hierarchy/depth)
    let result = parse_str("hierarchy/depth ge 0").expect("valid filter tree");
    assert_eq!(
        result,
        Expr::Compare(
            Expr::Identifier("hierarchy/depth".to_owned()).into(),
            CompareOperator::GreaterOrEqual,
            Expr::Value(Value::Number(BigDecimal::from_str("0").unwrap())).into()
        )
    );
}

#[test]
fn odata_navigation_path_with_and() {
    let result =
        parse_str("hierarchy/depth ge 0 and hierarchy/depth le 5").expect("valid filter tree");
    match result {
        Expr::And(left, right) => {
            assert_eq!(
                *left,
                Expr::Compare(
                    Expr::Identifier("hierarchy/depth".to_owned()).into(),
                    CompareOperator::GreaterOrEqual,
                    Expr::Value(Value::Number(BigDecimal::from_str("0").unwrap())).into()
                )
            );
            assert_eq!(
                *right,
                Expr::Compare(
                    Expr::Identifier("hierarchy/depth".to_owned()).into(),
                    CompareOperator::LessOrEqual,
                    Expr::Value(Value::Number(BigDecimal::from_str("5").unwrap())).into()
                )
            );
        }
        other => panic!("expected And, got: {other:?}"),
    }
}

#[test]
fn odata_navigation_path_parent_id_eq_uuid() {
    let result = parse_str("hierarchy/parent_id eq 11111111-2222-3333-4444-555555555555")
        .expect("valid filter tree");
    assert_eq!(
        result,
        Expr::Compare(
            Expr::Identifier("hierarchy/parent_id".to_owned()).into(),
            CompareOperator::Equal,
            Expr::Value(Value::Uuid(
                uuid::Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap()
            ))
            .into()
        )
    );
}

#[test]
fn odata_navigation_path_leading_slash_rejected() {
    parse_str("/depth eq 1").expect_err("leading slash should be rejected");
}

#[test]
fn odata_navigation_path_empty_segment_rejected() {
    parse_str("hierarchy/ eq 1").expect_err("trailing slash with empty segment should be rejected");
}

#[test]
fn odata_navigation_path_double_slash_rejected() {
    parse_str("hierarchy//depth eq 1").expect_err("double slash should be rejected");
}

fn name_eq(name: &str, value: &str) -> Expr {
    Expr::Compare(
        Expr::Identifier(name.to_owned()).into(),
        Equal,
        Expr::Value(Value::String(value.to_owned())).into(),
    )
}

/// `levels` copies of `open`, a comparison, and `levels` copies of `close`.
fn nested(open: &str, close: &str, levels: usize) -> String {
    format!("{}a eq 1{}", open.repeat(levels), close.repeat(levels))
}

#[test]
fn nesting_is_accepted_up_to_the_limit() {
    for (open, close) in [
        ("(", ")"),
        ("not ", ""),
        ("f(", ")"),
        ("a in (", ")"),
        ("a eq f(", ")"),
    ] {
        parse_str(nested(open, close, MAX_NESTING)).expect(open);
        let error = parse_str(nested(open, close, MAX_NESTING + 1)).expect_err(open);
        assert!(
            error.to_string().contains("nested levels"),
            "{open}: {error}"
        );
    }
    // Two levels each
    parse_str(nested("not (", ")", MAX_NESTING.div_euclid(2))).expect("not (");
    parse_str(nested("not (", ")", MAX_NESTING.div_euclid(2) + 1)).expect_err("not (");
}

/// Checks that a filter is refused. The parser runs in its own thread, so if it reads
/// a text again and again, the test fails and does not block the whole run.
fn refused_in_time(filter: String) {
    let start: String = filter.chars().take(20).collect();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(parse_str(filter).is_err()));
    let refused = receiver
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap_or_else(|_| panic!("no answer in 10 seconds: {start}"));
    assert!(refused, "{start}");
}

/// Without a limit, each of these aborts the process with a stack overflow.
#[test]
fn a_very_deep_filter_is_an_error_and_not_a_stack_overflow() {
    for open in ["(", "not ", "not(", "f(", "a in (", "a eq f("] {
        refused_in_time(open.repeat(100_000));
    }
    refused_in_time(nested("(", ")", 100_000));
}

#[test]
fn parentheses_in_a_string_or_side_by_side_are_not_nesting() {
    let text = "(".repeat(MAX_NESTING * 2);
    parse_str(format!("a eq '{text}'")).expect("a string");
    let groups = vec!["(a eq 1)"; MAX_NESTING * 2].join(" or ");
    parse_str(groups).expect("groups side by side");
}

#[test]
fn logical_operators_are_accepted_up_to_the_limit() {
    for operator in [" or ", " and "] {
        let chain = |operators: usize| vec!["a"; operators + 1].join(operator);
        parse_str(chain(MAX_LOGICAL_OPERATORS)).expect(operator);
        let error = parse_str(chain(MAX_LOGICAL_OPERATORS + 1)).expect_err(operator);
        assert!(
            error.to_string().contains("operators"),
            "{operator}: {error}"
        );
        parse_str(chain(100_000)).expect_err(operator);
    }
}

#[test]
fn logical_operators_are_counted_over_all_groups() {
    let group = format!("({})", vec!["a"; 600].join(" or "));
    parse_str(format!("{group} or b")).expect("one group");
    parse_str(format!("{group} and {group}")).expect_err("two groups");
}

/// Each level used to double the time, so 160 bytes were enough to keep a thread
/// busy for days.
#[test]
fn a_wrong_filter_with_nested_not_is_refused_quickly() {
    for open in ["not(", "not (", "not f("] {
        refused_in_time(open.repeat(50));
    }
}

#[test]
fn a_property_that_starts_with_not_is_not_a_negation() {
    for name in ["notes", "not_before", "not1"] {
        assert_eq!(
            parse_str(format!("{name} eq 'x'")).expect("valid filter tree"),
            name_eq(name, "x")
        );
    }
    assert_eq!(
        parse_str("not(a eq 'x')").expect("valid filter tree"),
        Expr::Not(name_eq("a", "x").into())
    );
}

/// The ABNF does not reserve `not`, so it is a name wherever it cannot be the operator.
#[test]
fn not_is_a_name_where_it_is_not_the_operator() {
    let not = || Expr::Identifier("not".to_owned());
    assert_eq!(
        parse_str("x eq not").expect("right operand"),
        Expr::Compare(Expr::Identifier("x".to_owned()).into(), Equal, not().into())
    );
    for path in ["x/not", "not/flag", "not/not"] {
        assert_eq!(
            parse_str(format!("{path} eq 'x'")).expect(path),
            name_eq(path, "x")
        );
    }
    assert_eq!(
        parse_str("not not/flag eq 'x'").expect("operator, then path"),
        Expr::Not(name_eq("not/flag", "x").into())
    );
    assert_eq!(parse_str("not").expect("alone"), not());
    assert_eq!(
        parse_str("f(not)").expect("argument"),
        Expr::Function("f".to_owned(), vec![not()])
    );
}

/// Whitespace or `(` after `not` makes it the operator, with no second attempt as a name.
#[test]
fn not_before_whitespace_or_a_parenthesis_is_the_operator() {
    for raw in [
        "not a eq 'x'",
        "not\ta eq 'x'",
        "not\na eq 'x'",
        "not\ra eq 'x'",
        "not(a eq 'x')",
        "not (a eq 'x')",
    ] {
        assert_eq!(
            parse_str(raw).expect(raw),
            Expr::Not(name_eq("a", "x").into()),
            "{raw:?}"
        );
    }
    for raw in ["not eq 1", "not(a, b)", "not()", "not /flag eq 1"] {
        parse_str(raw).expect_err(raw);
    }
}

#[test]
fn a_name_that_starts_with_a_literal_is_a_property() {
    for name in ["nullable", "null_reason", "true_flag", "falsey", "NULLABLE"] {
        assert_eq!(
            parse_str(format!("{name} eq 'x'")).expect("valid filter tree"),
            name_eq(name, "x")
        );
    }
    for (raw, value) in [
        ("a eq null", Value::Null),
        ("a eq NULL", Value::Null),
        ("(a eq true)", Value::Bool(true)),
        ("f(a eq False)", Value::Bool(false)),
    ] {
        let tree = format!("{:?}", parse_str(raw).expect(raw));
        assert!(tree.contains(&format!("{value:?}")), "{raw}: {tree}");
    }
}

#[test]
fn a_name_that_starts_with_an_operator_is_not_the_operator() {
    for raw in ["a eq 1 order eq 2", "a eq 1 android eq 2"] {
        parse_str(raw).expect_err(raw);
    }
    for raw in [
        "(a eq 1)or(b eq 2)",
        "(a eq 1)and(b eq 2)",
        "order eq 1 and android eq 2",
    ] {
        parse_str(raw).expect(raw);
    }
}

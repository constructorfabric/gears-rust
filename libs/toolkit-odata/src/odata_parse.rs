use crate::odata_filters::{CompareOperator, Expr, ParseError, Value};
use bigdecimal::BigDecimal;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, Utc};
use std::cell::Cell;
use std::str::FromStr;
use uuid::Uuid;

/// The deepest nesting of a filter: parentheses, function arguments, lists, and
/// `not`. So `not (` is two levels. The parser and every reader of the AST are recursive, so without a
/// limit a short filter from a client can overflow the stack, which aborts the
/// whole process.
pub const MAX_NESTING: usize = 100;

/// The most `and` and `or` operators of a filter. A chain of them needs no
/// nesting in the text, but each one makes the AST a level deeper.
pub const MAX_LOGICAL_OPERATORS: usize = 1000;

/// Parses an `OData` v4 `$filter` expression string into an `Expr` AST.
///
/// A result containing the parsed `Expr` on success, or an `Error` on failure.
///
/// # Errors
/// Returns `ParseError::Parsing` if the filter string is malformed, if its
/// expressions are nested deeper than 100 levels (`not (` is two), or if it has more than 1000
/// `and` and `or` operators.
///
/// ```rust,ignore
/// use toolkit_odata::odata_filters::parse_str;
///
/// let filter = "name eq 'John' and isActive eq true";
/// let result = parse_str(filter).expect("valid filter tree");
/// ```
pub fn parse_str(query: impl AsRef<str>) -> Result<Expr, ParseError> {
    match odata_filter::parse_str(query.as_ref().trim(), &Cell::new(0)) {
        Ok(expr) => expr,
        Err(error) => Err(ParseError::Parsing(error.to_string())),
    }
}

/// Adds the operators of one chain to the operators of the whole filter.
/// Called before the chain becomes a tree, so the depth of the AST is bounded. The
/// code that reads the AST needs its own stack for each level. The conversion into
/// a database condition (`expr_to_condition` in `toolkit-db`) of a chain at the limit
/// fits in 1 MiB of stack in a release build. In a debug build it needs more than
/// 4 MiB, and overflows a 2 MiB stack after about 300 operators.
fn count_operators(total: &Cell<usize>, chain: usize) -> Result<(), ParseError> {
    total.set(total.get().saturating_add(chain));
    if total.get() > MAX_LOGICAL_OPERATORS {
        return Err(ParseError::Parsing(format!(
            "more than {MAX_LOGICAL_OPERATORS} `and` and `or` operators"
        )));
    }
    Ok(())
}

enum AfterValueExpr {
    Compare(CompareOperator, Box<Expr>),
    In(Vec<Expr>),
    End,
}

peg::parser! {
    /// Parses `OData` v4 `$filter` expressions.
    grammar odata_filter(operators: &Cell<usize>) for str {
        use super::{Expr, CompareOperator, MAX_NESTING, Value, ParseError, count_operators};

        /// Entry point for parsing a filter expression string.
        pub(super) rule parse_str() -> Result<Expr, ParseError>
            = filter(0)

        /// Refuses an expression that is nested too deep. Every rule that can
        /// contain itself passes its own depth on, and a nested one gets `depth + 1`.
        rule nesting(depth: usize)
            = {? if depth > MAX_NESTING { Err("an expression with fewer nested levels") } else { Ok(()) } }

        /// Parses a filter expression (alias for `or_expr`).
        rule filter(depth: usize) -> Result<Expr, ParseError>
            = or_expr(depth)

        /// Parses a left-associative chain of `and_expr` separated by "or".
        rule or_expr(depth: usize) -> Result<Expr, ParseError>
            = l:and_expr(depth) rest:(_ "or" word_end() _ r:and_expr(depth) { r })* {
                count_operators(operators, rest.len())?;
                rest.into_iter().fold(l, |acc, r| Ok(Expr::Or(Box::new(acc?), Box::new(r?))))
            }

        /// Parses a left-associative chain of `unary_expr` separated by "and".
        rule and_expr(depth: usize) -> Result<Expr, ParseError>
            = l:unary_expr(depth) rest:(_ "and" word_end() _ r:unary_expr(depth) { r })* {
                count_operators(operators, rest.len())?;
                rest.into_iter().fold(l, |acc, r| Ok(Expr::And(Box::new(acc?), Box::new(r?))))
            }

        /// Parses "not" prefix or falls through to a primary expression.
        rule unary_expr(depth: usize) -> Result<Expr, ParseError>
            = nesting(depth) e:unary_expr_inside(depth) { e }

        rule unary_expr_inside(depth: usize) -> Result<Expr, ParseError>
            = not_keyword() _ e:unary_expr(depth + 1) { Ok(Expr::Not(Box::new(e?))) }
            / !not_keyword() e:any_expr(depth) { e }

        /// Matches `not` as the operator: only before whitespace or `(`. So `notes` and
        /// `not/flag` are properties, and `not` alone is a name, as in `x eq not`.
        ///
        /// The OData ABNF does not reserve `not`. It is a decision of this parser that
        /// `not (` and `not ` at the start of an expression are always the operator, so
        /// a function `not(...)` or a property in `not eq 1` is refused there. There is
        /// no second attempt: if `not(...)` was tried again as a call of a function,
        /// each level would double the time to refuse a wrong filter.
        rule not_keyword()
            = "not" &[' '|'\t'|'\n'|'\r'|'(']

        /// The end of a keyword. Without it, the start of a longer name is taken for
        /// the keyword, for example `null` in `nullable`.
        rule word_end()
            = !['a'..='z'|'A'..='Z'|'_'|'0'..='9']

        /// Parses any expression, including grouped expressions and value expressions.
        rule any_expr(depth: usize) -> Result<Expr, ParseError>
            = "(" _ e:filter(depth + 1) _ ")" { e }
            / l:value_expr(depth) _ r:after_value_expr(depth) { Ok(match r? {
                AfterValueExpr::Compare(op, r) => Expr::Compare(Box::new(l?), op, r),
                AfterValueExpr::In(r) => Expr::In(Box::new(l?), r),
                AfterValueExpr::End => l?,
            }) }

        /// Parses an expression that comes after a value.
        rule after_value_expr(depth: usize) -> Result<AfterValueExpr, ParseError>
            = op:comparison_op() _ r:value_expr(depth) { Ok(AfterValueExpr::Compare(op, Box::new(r?))) }
            / "in" _ "(" _ r:filter_list(depth + 1) _ ")" { Ok(AfterValueExpr::In(r?)) }
            / { Ok(AfterValueExpr::End) }

        /// Parses a value expression, which can be a function call, a value, or a property path.
        rule value_expr(depth: usize) -> Result<Expr, ParseError>
            = function_call(depth)
            / v:value() { Ok(Expr::Value(v?)) }
            / p:property_path() { Ok(Expr::Identifier(p)) }

        /// Parses a comparison operator.
        rule comparison_op() -> CompareOperator
            = "eq" { CompareOperator::Equal }
            / "ne" { CompareOperator::NotEqual }
            / "gt" { CompareOperator::GreaterThan }
            / "ge" { CompareOperator::GreaterOrEqual }
            / "lt" { CompareOperator::LessThan }
            / "le" { CompareOperator::LessOrEqual }

        /// Parses a function call with a name and arguments.
        rule function_call(depth: usize) -> Result<Expr, ParseError>
            = f:identifier() _ "(" _ l:filter_list(depth + 1) _ ")" { Ok(Expr::Function(f, l?)) }

        /// Parses an OData property path (e.g., `hierarchy/depth`, `address/city`).
        /// OData 4.01 ABNF §5.1.1.15 — property paths use `/` as segment separator:
        ///   firstMemberExpr = memberExpr / inscopeVariableExpr [ "/" memberExpr ]
        /// Spec: https://docs.oasis-open.org/odata/odata/v4.01/os/abnf/odata-abnf-construction-rules.txt
        rule property_path() -> String
            = s:$(identifier() ("/" identifier())*) { s.to_owned() }

        /// Parses an OData identifier (no `/`).
        /// OData 4.01 ABNF §9:
        ///   odataIdentifier = identifierLeadingCharacter *127identifierCharacter
        ///   identifierCharacter = ALPHA / "_" / DIGIT
        /// Spec: https://docs.oasis-open.org/odata/odata/v4.01/os/abnf/odata-abnf-construction-rules.txt
        rule identifier() -> String
            = s:$(['a'..='z'|'A'..='Z'|'_']['a'..='z'|'A'..='Z'|'_'|'0'..='9']*) { s.to_owned() }

        /// Parses a value, which can be a string, datetime, date, time, number, boolean, or null.
        rule value() -> Result<Value, ParseError>
            = string_value()
            / datetime_value()
            / date_value()
            / time_value()
            / uuid_value()
            / number_value()
            / v:bool_value() { Ok(v) }
            / v:null_value() { Ok(v) }

        /// Parses a boolean value.
        rule bool_value() -> Value
            = ['t'|'T']['r'|'R']['u'|'U']['e'|'E'] word_end() { Value::Bool(true) }
            / ['f'|'F']['a'|'A']['l'|'L']['s'|'S']['e'|'E'] word_end() { Value::Bool(false) }

        /// Parses a numeric value.
        rule number_value() -> Result<Value, ParseError>
            = n:$(['+' | '-']? ['0'..='9']+ ("." ['0'..='9']*)?) { Ok(Value::Number(BigDecimal::from_str(n).map_err(|_| ParseError::ParsingNumber)?)) }

        /// Parses a uuid value.
        rule uuid_value() -> Result<Value, ParseError>
            = id:$(hex()*<8> "-" hex()*<4> "-" hex()*<4> "-" hex()*<4> "-" hex()*<12> ) { Ok(Value::Uuid(Uuid::parse_str(id).map_err(|_| ParseError::ParsingUuid)?)) }

        /// Parses a single hexadecimal digit.
        rule hex() -> char
            = ['0'..='9'|'a'..='f'|'A'..='F']

        /// Parses a time value in the format `HH:MM:SS` or `HH:MM`.
        rule time() -> Result<NaiveTime, ParseError>
            = hm:$($(['0'..='9']*<1,2>) ":" $(['0'..='9']*<2>)) s:$(":" $(['0'..='9']*<2>))? ms:$("." $(['0'..='9']*<1,9>))? {
                match (s, ms) {
                    (Some(s), Some(ms)) => NaiveTime::parse_from_str(&format!("{hm}{s}{ms}"), "%H:%M:%S%.f"),
                    (Some(s), None) => NaiveTime::parse_from_str(&format!("{hm}{s}"), "%H:%M:%S"),
                    (None, _) => NaiveTime::parse_from_str(hm, "%H:%M"),
                }.map_err(|_| ParseError::ParsingTime)
            }

        /// Parses a time value.
        rule time_value() -> Result<Value, ParseError>
            = t:time() { Ok(Value::Time(t?)) }

        /// Parses a date value in the format `YYYY-MM-DD`.
        rule date() -> Result<NaiveDate, ParseError>
            = d:$($(['0'..='9']*<4>) "-" $(['0'..='9']*<2>) "-" $(['0'..='9']*<2>)) { NaiveDate::parse_from_str(d, "%Y-%m-%d").map_err(|_| ParseError::ParsingDate) }

        /// Parses a date value.
        rule date_value() -> Result<Value, ParseError>
            = d:date() { Ok(Value::Date(d?)) }

        /// Parses a named timezone.
        rule timezone_name() -> Result<chrono_tz::Tz, ParseError>
            = z:$(['a'..='z'|'A'..='Z'|'-'|'_'|'/'|'+']['a'..='z'|'A'..='Z'|'-'|'_'|'/'|'+'|'0'..='9']+) { z.parse::<chrono_tz::Tz>().map_err(|_| ParseError::ParsingTimeZoneNamed) }

        /// Parses a timezone offset.
        rule timezone_offset() -> Result<FixedOffset, ParseError>
            = "Z" { "+0000".parse().map_err(|_| ParseError::ParsingTimeZone) }
            / z:$($(['-'|'+']) $(['0'..='9']*<2>) ":"? $(['0'..='9']*<2>)) { z.parse().map_err(|_| ParseError::ParsingTimeZone) }
            / z:$($(['-'|'+']) $(['0'..='9']*<2>)) { format!("{z}00").parse().map_err(|_| ParseError::ParsingTimeZone) }

        /// Parses a datetime value in the format `YYYY-MM-DDTHH:MM:SSZ` or `YYYY-MM-DDTHH:MM:SS+01:00`.
        rule datetime() -> Result<DateTime<Utc>, ParseError>
            = d:date() "T" t:time() z:timezone_offset() { Ok(d?.and_time(t?).and_local_timezone(z?).earliest().ok_or(ParseError::ParsingDateTime)?.to_utc()) }
            / d:date() "T" t:time() z:timezone_name() { Ok(d?.and_time(t?).and_local_timezone(z?).earliest().ok_or(ParseError::ParsingDateTime)?.to_utc()) }

        /// Parses a datetime value.
        rule datetime_value() -> Result<Value, ParseError>
            = dt:datetime() { Ok(Value::DateTime(dt?)) }

        /// Parses a string value enclosed in single quotes.
        rule string_value() -> Result<Value, ParseError>
            = "'" s:quote_escaped_string_content()* "'" { Ok(Value::String(s.into_iter().collect::<Result<Vec<_>, _>>()?.into_iter().collect())) }

        rule quote_escaped_string_content() -> Result<char, ParseError>
            = "''" { Ok('\'') }
            / c:[^'\''] { Ok(c) }

        /// Parses a null value.
        rule null_value() -> Value
            = ['n'|'N']['u'|'U']['l'|'L']['l'|'L'] word_end() { Value::Null }

        /// Parses a list of value expressions separated by commas.
        rule value_list(depth: usize) -> Result<Vec<Expr>, ParseError>
            = v:value_expr(depth) ** ( _ "," _ ) { v.into_iter().collect() }

        /// Parses a list of filter expressions separated by commas.
        rule filter_list(depth: usize) -> Result<Vec<Expr>, ParseError>
            = v:filter(depth) ** ( _ "," _ ) { v.into_iter().collect() }

        /// Matches zero or more whitespace characters.
        rule _()
            = [' '|'\t'|'\n'|'\r']*
    }
}

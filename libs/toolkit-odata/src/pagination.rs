//! Filter hashing utilities for `OData` pagination

use crate::ast;
use chrono::SecondsFormat;

/// Normalize filter AST for consistent hashing
/// Produces a stable string representation for deterministic hashing
#[must_use]
pub fn normalize_filter_for_hash(expr: &ast::Expr) -> String {
    /// `AND(OR(a,b),c)` is the operators from the last to the first, the first operand,
    /// and then the others.
    fn write_expr(out: &mut String, expr: &ast::Expr) {
        let (first, rest) = expr.split_chain();
        for (op, _) in rest.iter().rev() {
            out.push_str(match op {
                ast::LogicalOperator::And => "AND(",
                ast::LogicalOperator::Or => "OR(",
            });
        }
        write_operand(out, first);
        for (_, operand) in rest {
            out.push(',');
            write_expr(out, operand);
            out.push(')');
        }
    }

    fn write_list(out: &mut String, list: &[ast::Expr]) {
        for (i, item) in list.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_expr(out, item);
        }
    }

    fn write_operand(out: &mut String, expr: &ast::Expr) {
        match expr {
            ast::Expr::And(..) | ast::Expr::Or(..) => write_expr(out, expr),
            ast::Expr::Not(inner) => {
                out.push_str("NOT(");
                write_expr(out, inner);
                out.push(')');
            }
            ast::Expr::Compare(left, op, right) => {
                out.push_str("CMP(");
                write_expr(out, left);
                out.push_str(match op {
                    ast::CompareOperator::Eq => ",EQ,",
                    ast::CompareOperator::Ne => ",NE,",
                    ast::CompareOperator::Gt => ",GT,",
                    ast::CompareOperator::Ge => ",GE,",
                    ast::CompareOperator::Lt => ",LT,",
                    ast::CompareOperator::Le => ",LE,",
                });
                write_expr(out, right);
                out.push(')');
            }
            ast::Expr::In(expr, list) => {
                out.push_str("IN(");
                write_expr(out, expr);
                out.push(',');
                write_list(out, list);
                out.push(')');
            }
            ast::Expr::Function(name, args) => {
                out.push_str("FN(");
                out.push_str(&name.to_lowercase());
                out.push(',');
                write_list(out, args);
                out.push(')');
            }
            ast::Expr::Identifier(name) => {
                out.push_str("ID(");
                out.push_str(&name.to_lowercase());
                out.push(')');
            }
            ast::Expr::Value(value) => out.push_str(&normalize_value(value)),
        }
    }

    fn normalize_value(value: &ast::Value) -> String {
        match value {
            ast::Value::Null => "NULL".to_owned(),
            ast::Value::Bool(b) => format!("BOOL({b})"),
            ast::Value::Number(n) => format!("NUM({})", n.normalized()),
            ast::Value::Uuid(u) => {
                format!("UUID({})", u.as_hyphenated().to_string().to_lowercase())
            }
            ast::Value::DateTime(dt) => {
                format!(
                    "DATETIME({})",
                    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
                )
            }
            ast::Value::Date(d) => format!("DATE({})", d.format("%Y-%m-%d")),
            ast::Value::Time(t) => format!("TIME({})", t.format("%H:%M:%S%.f")),
            ast::Value::String(s) => format!("STR({s})"),
        }
    }

    let mut out = String::new();
    write_expr(&mut out, expr);
    out
}

/// Generate a short hash from a filter expression for cursor consistency checks
/// Returns a 16-character hex string (64-bit hash)
#[must_use]
pub fn short_filter_hash(expr: Option<&ast::Expr>) -> Option<String> {
    /// FNV-1a 64-bit hash — deterministic, non-cryptographic fingerprint.
    ///
    /// Algorithm is a public specification (Fowler–Noll–Vo) with fixed constants,
    /// guaranteeing identical output across all Rust versions and platforms.
    fn fnv1a_64(bytes: &[u8]) -> u64 {
        const BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01B3;
        let mut hash = BASIS;
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
        hash
    }

    expr.map(|e| {
        let normalized = normalize_filter_for_hash(e);
        format!("{:016x}", fnv1a_64(normalized.as_bytes()))
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::ast::{CompareOperator, Expr, Value};

    #[test]
    fn test_normalize_filter_consistency() {
        // Test that the same logical filter produces the same normalized string
        let expr1 = Expr::Compare(
            Box::new(Expr::Identifier("name".to_owned())),
            CompareOperator::Eq,
            Box::new(Expr::Value(Value::String("test".to_owned()))),
        );

        let expr2 = Expr::Compare(
            Box::new(Expr::Identifier("name".to_owned())),
            CompareOperator::Eq,
            Box::new(Expr::Value(Value::String("test".to_owned()))),
        );

        assert_eq!(
            normalize_filter_for_hash(&expr1),
            normalize_filter_for_hash(&expr2)
        );
    }

    #[test]
    fn test_short_filter_hash_consistency() {
        let expr = Expr::Compare(
            Box::new(Expr::Identifier("id".to_owned())),
            CompareOperator::Gt,
            Box::new(Expr::Value(Value::Number(42.into()))),
        );

        let hash1 = short_filter_hash(Some(&expr));
        let hash2 = short_filter_hash(Some(&expr));

        assert_eq!(hash1, hash2);
        assert!(hash1.is_some());
        assert_eq!(hash1.as_ref().unwrap().len(), 16); // 8 bytes = 16 hex chars
    }

    #[test]
    fn test_short_filter_hash_none() {
        assert_eq!(short_filter_hash(None), None);
    }
}

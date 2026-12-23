use std::fmt;

use thiserror::Error;

use crate::ast as odata_ast;

pub use crate::ast::Value as ODataValue;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    String,
    I64,
    F64,
    Bool,
    Uuid,
    DateTimeUtc,
    Date,
    Time,
    Decimal,
}

impl fmt::Display for FieldKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FieldKind::String => write!(f, "String"),
            FieldKind::I64 => write!(f, "I64"),
            FieldKind::F64 => write!(f, "F64"),
            FieldKind::Bool => write!(f, "Bool"),
            FieldKind::Uuid => write!(f, "Uuid"),
            FieldKind::DateTimeUtc => write!(f, "DateTimeUtc"),
            FieldKind::Date => write!(f, "Date"),
            FieldKind::Time => write!(f, "Time"),
            FieldKind::Decimal => write!(f, "Decimal"),
        }
    }
}

pub trait FilterField: Copy + Eq + std::hash::Hash + fmt::Debug + 'static {
    const FIELDS: &'static [Self];

    fn name(&self) -> &'static str;

    fn kind(&self) -> FieldKind;

    /// The operators this field serves, when fewer than its kind allows.
    ///
    /// `None`, the default, serves every operator [`FieldKind::allows`]. A list narrows that:
    /// the contract (`$filter` description and `x-odata-filter.allowedFields`) publishes the
    /// list in its order, and [`parse_odata_filter`] refuses the operators it leaves out, so a
    /// caller reading the contract and a caller probing the endpoint get the same answer.
    ///
    /// The list must be a non-empty subset of what the kind allows, without repeats;
    /// [`published_ops_error`] names the first violation and `with_odata_filter` panics on it
    /// at registration. The parser never widens past the kind, whatever the list says.
    fn published_ops(&self) -> Option<&'static [FilterOp]> {
        None
    }

    /// Whether the parser accepts `op` on this field: the kind allows it and
    /// [`published_ops`](Self::published_ops), when given, lists it.
    fn serves(&self, op: FilterOp) -> bool {
        self.kind().allows(op) && self.published_ops().is_none_or(|ops| ops.contains(&op))
    }

    /// Whether the field can be absent, so that `null` compares with it: `field eq null` asks for
    /// the rows where it is absent and `field ne null` for the rows where it is present.
    ///
    /// Opt-in, `false` by default: `null` is then a value outside the field's kind and is refused
    /// like any other mistyped value (`FilterError::TypeMismatch`), with every operator and inside
    /// `in`. A consumer that evaluates the filter itself (an `IdP` plugin matching users, say)
    /// therefore never sees a `null` it has no answer for unless its field says it can be absent.
    /// On a nullable field an ordering with `null` is refused, and so is `null` inside `in`.
    fn nullable(&self) -> bool {
        false
    }

    /// Whether `$orderby` (and so a pagination cursor) may sort on this field. `true` by default.
    ///
    /// A filter-only field returns `false`: `with_odata_orderby` leaves it out of the `$orderby`
    /// description and `x-odata-orderby.allowedFields`, and the default
    /// `FieldToColumn::is_orderable` in `toolkit-db` refuses it in `$orderby`, so the contract
    /// and the runtime check read one flag.
    fn orderable(&self) -> bool {
        true
    }

    fn from_name(name: &str) -> Option<Self> {
        // Try exact match first (handles both simple names and slash-delimited property paths
        // like "hierarchy/depth" if the enum defines them).
        let exact = Self::FIELDS
            .iter()
            .copied()
            .find(|f| f.name().eq_ignore_ascii_case(name));
        if exact.is_some() {
            return exact;
        }
        // Fallback: resolve by the last segment of a property path (e.g. "depth" from
        // "hierarchy/depth") so field enums that only define simple names still work.
        //
        // Note: if multiple fields share the same terminal segment this returns the
        // first match. Callers that define ambiguous field names should override
        // `from_name` with explicit slash-delimited entries.
        if let Some(last) = name.rsplit('/').next()
            && last != name
        {
            let mut iter = Self::FIELDS
                .iter()
                .copied()
                .filter(|f| f.name().eq_ignore_ascii_case(last));
            if let Some(first) = iter.next() {
                // Ambiguous: more than one field shares the same terminal segment.
                // Return None so the caller reports UnknownField instead of silently
                // picking the wrong field.
                if iter.next().is_some() {
                    return None;
                }
                return Some(first);
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    In,
    Contains,
    StartsWith,
    EndsWith,
    And,
    Or,
}

impl FieldKind {
    /// Whether a field of this kind accepts `op`.
    ///
    /// This is the table `OperationBuilder::with_odata_filter` publishes as
    /// each endpoint's `x-odata-filter.allowedFields`, so what a caller reads
    /// in the contract is what the parser enforces: ordering operators are
    /// meaningless on a `Bool` or a `Uuid`, and the string functions only
    /// apply to `String`. A field may serve fewer operators than its kind
    /// allows through [`FilterField::published_ops`]; it can never serve more.
    #[must_use]
    pub const fn allows(self, op: FilterOp) -> bool {
        match self {
            Self::String => matches!(
                op,
                FilterOp::Eq
                    | FilterOp::Ne
                    | FilterOp::In
                    | FilterOp::Contains
                    | FilterOp::StartsWith
                    | FilterOp::EndsWith
            ),
            Self::Uuid => matches!(op, FilterOp::Eq | FilterOp::Ne | FilterOp::In),
            Self::Bool => matches!(op, FilterOp::Eq | FilterOp::Ne),
            Self::I64 | Self::F64 | Self::Decimal | Self::DateTimeUtc | Self::Date | Self::Time => {
                matches!(
                    op,
                    FilterOp::Eq
                        | FilterOp::Ne
                        | FilterOp::Gt
                        | FilterOp::Ge
                        | FilterOp::Lt
                        | FilterOp::Le
                        | FilterOp::In
                )
            }
        }
    }
}

/// The first way `F`'s [`FilterField::published_ops`] declarations break their
/// contract, as a message naming the field and the operator, or `None` when
/// every field's list is a non-empty subset of what its kind allows without
/// repeats.
#[must_use]
pub fn published_ops_error<F: FilterField>() -> Option<String> {
    for field in F::FIELDS {
        let Some(ops) = field.published_ops() else {
            continue;
        };
        let name = field.name();
        if ops.is_empty() {
            return Some(format!(
                "field `{name}` publishes no operators; return None to publish every operator \
                 its kind allows"
            ));
        }
        for (index, op) in ops.iter().enumerate() {
            if !field.kind().allows(*op) {
                return Some(format!(
                    "field `{name}` publishes `{op}`, which its kind {} does not allow",
                    field.kind()
                ));
            }
            if ops[..index].contains(op) {
                return Some(format!("field `{name}` publishes `{op}` twice"));
            }
        }
    }
    None
}

impl fmt::Display for FilterOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FilterOp::Eq => write!(f, "eq"),
            FilterOp::Ne => write!(f, "ne"),
            FilterOp::Gt => write!(f, "gt"),
            FilterOp::Ge => write!(f, "ge"),
            FilterOp::Lt => write!(f, "lt"),
            FilterOp::Le => write!(f, "le"),
            FilterOp::In => write!(f, "in"),
            FilterOp::Contains => write!(f, "contains"),
            FilterOp::StartsWith => write!(f, "startswith"),
            FilterOp::EndsWith => write!(f, "endswith"),
            FilterOp::And => write!(f, "and"),
            FilterOp::Or => write!(f, "or"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum FilterNode<F: FilterField> {
    Binary {
        field: F,
        op: FilterOp,
        value: ODataValue,
    },
    InList {
        field: F,
        values: Vec<ODataValue>,
    },
    Composite {
        op: FilterOp,
        children: Vec<FilterNode<F>>,
    },
    Not(Box<FilterNode<F>>),
}

impl<F: FilterField> FilterNode<F> {
    pub fn binary(field: F, op: FilterOp, value: ODataValue) -> Self {
        FilterNode::Binary { field, op, value }
    }

    #[must_use]
    pub fn and(children: Vec<FilterNode<F>>) -> Self {
        FilterNode::Composite {
            op: FilterOp::And,
            children,
        }
    }

    #[must_use]
    pub fn or(children: Vec<FilterNode<F>>) -> Self {
        FilterNode::Composite {
            op: FilterOp::Or,
            children,
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn not(inner: FilterNode<F>) -> Self {
        FilterNode::Not(Box::new(inner))
    }
}

#[derive(Debug, Error, Clone)]
pub enum FilterError {
    #[error("Unknown field: {0}")]
    UnknownField(String),

    #[error("Type mismatch for field {field}: expected {expected}, got {got}")]
    TypeMismatch {
        field: String,
        expected: FieldKind,
        got: String,
    },

    #[error("Unsupported operation: {0}")]
    UnsupportedOperation(String),

    #[error("Invalid filter expression: {0}")]
    InvalidExpression(String),

    #[error("Field-to-field comparisons are not supported")]
    FieldToFieldComparison,

    #[error("Bare identifier in filter: {0}")]
    BareIdentifier(String),

    #[error("Bare literal in filter")]
    BareLiteral,
}

pub type FilterResult<T> = Result<T, FilterError>;

/// Parse an `OData` filter string into a typed `FilterNode`.
///
/// # Errors
///
/// Returns `FilterError::InvalidExpression` if parsing fails
/// or the expression cannot be converted into a typed filter node.
pub fn parse_odata_filter<F: FilterField>(raw: &str) -> FilterResult<FilterNode<F>> {
    use crate::odata_filters::parse_str;

    let ast = parse_str(raw).map_err(|e| FilterError::InvalidExpression(format!("{e:?}")))?;
    let ast: odata_ast::Expr = ast.into();
    convert_expr_to_filter_node::<F>(&ast)
}

/// Convert a parsed `OData` AST expression into a typed `FilterNode`.
///
/// # Errors
///
/// Returns `FilterError` if the expression is invalid, references unknown fields, uses unsupported
/// operations, or contains type mismatches.
pub fn convert_expr_to_filter_node<F: FilterField>(
    expr: &odata_ast::Expr,
) -> FilterResult<FilterNode<F>> {
    use odata_ast::Expr as E;

    // A chain of `and`/`or` is as deep as it is long, so its left side is read in a
    // loop. The result keeps the shape of the AST: two children for each operator.
    let mut chain = Vec::new();
    let mut first = expr;
    loop {
        match first {
            E::And(left, right) => {
                chain.push((FilterOp::And, &**right));
                first = left;
            }
            E::Or(left, right) => {
                chain.push((FilterOp::Or, &**right));
                first = left;
            }
            _ => break,
        }
    }

    let mut node = match first {
        E::Not(inner) => FilterNode::not(convert_expr_to_filter_node::<F>(inner)?),
        predicate => convert_predicate::<F>(predicate)?,
    };
    for (op, right) in chain.into_iter().rev() {
        let children = vec![node, convert_expr_to_filter_node::<F>(right)?];
        node = FilterNode::Composite { op, children };
    }
    Ok(node)
}

/// Converts an expression without logical operators. It is a function of its own, so
/// its large stack frame is not repeated for each nested level.
fn convert_predicate<F: FilterField>(expr: &odata_ast::Expr) -> FilterResult<FilterNode<F>> {
    use odata_ast::Expr as E;

    match expr {
        E::And(..) | E::Or(..) | E::Not(_) => convert_expr_to_filter_node::<F>(expr),

        E::Compare(left, op, right) => {
            let (field_name, value) = match (&**left, &**right) {
                (E::Identifier(name), E::Value(val)) => (name.as_str(), val.clone()),
                (E::Identifier(_), E::Identifier(_)) => {
                    return Err(FilterError::FieldToFieldComparison);
                }
                _ => {
                    return Err(FilterError::InvalidExpression(
                        "Comparison must be between field and value".to_owned(),
                    ));
                }
            };

            let field = F::from_name(field_name)
                .ok_or_else(|| FilterError::UnknownField(field_name.to_owned()))?;

            let filter_op = match op {
                odata_ast::CompareOperator::Eq => FilterOp::Eq,
                odata_ast::CompareOperator::Ne => FilterOp::Ne,
                odata_ast::CompareOperator::Gt => FilterOp::Gt,
                odata_ast::CompareOperator::Ge => FilterOp::Ge,
                odata_ast::CompareOperator::Lt => FilterOp::Lt,
                odata_ast::CompareOperator::Le => FilterOp::Le,
            };

            // On a field that can be absent, absence is not a value of the field's kind, so the
            // value check does not apply: `eq null` asks for the rows where the field is absent
            // and `ne null` for the rows where it is present. An ordering has no answer for it.
            // On any other field `null` falls through to the value check, which refuses it.
            if matches!(value, odata_ast::Value::Null) && field.nullable() {
                if !matches!(filter_op, FilterOp::Eq | FilterOp::Ne) {
                    return Err(FilterError::UnsupportedOperation(format!(
                        "`{filter_op}` with null on field `{field_name}`; only `eq null` and \
                         `ne null` compare with null"
                    )));
                }
                reject_unsupported_op(field, field_name, filter_op)?;
                return Ok(FilterNode::binary(field, filter_op, value));
            }

            validate_value_type(field, &value)?;
            reject_unsupported_op(field, field_name, filter_op)?;

            Ok(FilterNode::binary(field, filter_op, value))
        }

        E::Function(func_name, args) => {
            let name_lower = func_name.to_ascii_lowercase();
            match (name_lower.as_str(), args.as_slice()) {
                (
                    "contains",
                    [
                        E::Identifier(field_name),
                        E::Value(odata_ast::Value::String(s)),
                    ],
                ) => {
                    let field = F::from_name(field_name)
                        .ok_or_else(|| FilterError::UnknownField(field_name.clone()))?;

                    if field.kind() != FieldKind::String {
                        return Err(FilterError::TypeMismatch {
                            field: field_name.clone(),
                            expected: FieldKind::String,
                            got: "non-string".to_owned(),
                        });
                    }
                    reject_unsupported_op(field, field_name, FilterOp::Contains)?;

                    Ok(FilterNode::binary(
                        field,
                        FilterOp::Contains,
                        odata_ast::Value::String(s.clone()),
                    ))
                }
                (
                    "startswith",
                    [
                        E::Identifier(field_name),
                        E::Value(odata_ast::Value::String(s)),
                    ],
                ) => {
                    let field = F::from_name(field_name)
                        .ok_or_else(|| FilterError::UnknownField(field_name.clone()))?;

                    if field.kind() != FieldKind::String {
                        return Err(FilterError::TypeMismatch {
                            field: field_name.clone(),
                            expected: FieldKind::String,
                            got: "non-string".to_owned(),
                        });
                    }
                    reject_unsupported_op(field, field_name, FilterOp::StartsWith)?;

                    Ok(FilterNode::binary(
                        field,
                        FilterOp::StartsWith,
                        odata_ast::Value::String(s.clone()),
                    ))
                }
                (
                    "endswith",
                    [
                        E::Identifier(field_name),
                        E::Value(odata_ast::Value::String(s)),
                    ],
                ) => {
                    let field = F::from_name(field_name)
                        .ok_or_else(|| FilterError::UnknownField(field_name.clone()))?;

                    if field.kind() != FieldKind::String {
                        return Err(FilterError::TypeMismatch {
                            field: field_name.clone(),
                            expected: FieldKind::String,
                            got: "non-string".to_owned(),
                        });
                    }
                    reject_unsupported_op(field, field_name, FilterOp::EndsWith)?;

                    Ok(FilterNode::binary(
                        field,
                        FilterOp::EndsWith,
                        odata_ast::Value::String(s.clone()),
                    ))
                }
                _ => Err(FilterError::UnsupportedOperation(format!(
                    "Function '{func_name}'"
                ))),
            }
        }

        E::In(left, list) => {
            let field_name = match &**left {
                E::Identifier(name) => name.as_str(),
                _ => {
                    return Err(FilterError::InvalidExpression(
                        "IN operator requires a field identifier on the left side".to_owned(),
                    ));
                }
            };

            let field = F::from_name(field_name)
                .ok_or_else(|| FilterError::UnknownField(field_name.to_owned()))?;

            let mut values = Vec::with_capacity(list.len());
            for item in list {
                match item {
                    // An `in` list is a set of values; absence is asked with `eq null`. On a field
                    // that cannot be absent, the value check below refuses `null` as a mismatch.
                    E::Value(odata_ast::Value::Null) if field.nullable() => {
                        return Err(FilterError::InvalidExpression(format!(
                            "null is not a member of an `in` list on field `{field_name}`; \
                             compare with `eq null`"
                        )));
                    }
                    E::Value(val) => {
                        validate_value_type(field, val)?;
                        values.push(val.clone());
                    }
                    _ => {
                        return Err(FilterError::InvalidExpression(
                            "IN operator values must be literals".to_owned(),
                        ));
                    }
                }
            }

            if values.is_empty() {
                return Err(FilterError::InvalidExpression(
                    "IN operator requires at least one value".to_owned(),
                ));
            }

            reject_unsupported_op(field, field_name, FilterOp::In)?;

            Ok(FilterNode::InList { field, values })
        }

        E::Identifier(name) => Err(FilterError::BareIdentifier(name.clone())),
        E::Value(_) => Err(FilterError::BareLiteral),
    }
}

/// Refuse an operator the field does not serve, so the parser holds to the
/// same table the contract publishes: the kind's, narrowed by the field's
/// [`FilterField::published_ops`].
fn reject_unsupported_op<F: FilterField>(field: F, name: &str, op: FilterOp) -> FilterResult<()> {
    if field.serves(op) {
        Ok(())
    } else if field.kind().allows(op) {
        Err(FilterError::UnsupportedOperation(format!(
            "`{op}` on field `{name}`; the endpoint does not serve it"
        )))
    } else {
        Err(FilterError::UnsupportedOperation(format!(
            "`{op}` on field `{name}` of type {}",
            field.kind()
        )))
    }
}

fn validate_value_type<F: FilterField>(field: F, value: &odata_ast::Value) -> FilterResult<()> {
    use odata_ast::Value as V;

    let kind = field.kind();
    let matches = matches!(
        (kind, value),
        (FieldKind::String, V::String(_))
            | (
                FieldKind::I64 | FieldKind::F64 | FieldKind::Decimal,
                V::Number(_)
            )
            | (FieldKind::Bool, V::Bool(_))
            | (FieldKind::Uuid, V::Uuid(_))
            | (FieldKind::DateTimeUtc, V::DateTime(_))
            | (FieldKind::Date, V::Date(_))
            | (FieldKind::Time, V::Time(_))
    );

    if matches {
        Ok(())
    } else {
        Err(FilterError::TypeMismatch {
            field: field.name().to_owned(),
            expected: kind,
            got: value.to_string(),
        })
    }
}

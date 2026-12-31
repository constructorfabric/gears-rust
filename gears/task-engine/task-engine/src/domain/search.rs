//! Search of tasks by their standard fields (PRD §5.17).
//!
//! A search must cost the same however many tasks are stored. So it knows
//! two sort orders only, both served by an index, reads ended tasks only
//! inside a limited window of creation time, and pages by key, never by
//! offset.

use std::collections::HashMap;

use task_engine_sdk::{SearchOrder, TaskState, Urgency};
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use toolkit_odata::ast::Value;
use toolkit_odata::filter::{
    FieldKind, FilterError, FilterField, FilterNode, FilterOp, convert_expr_to_filter_node,
};
use toolkit_odata::{CursorV1, ODataOrderBy, OrderKey, SortDir};
use uuid::Uuid;

use crate::domain::error::DomainError;

/// Most conditions in one filter.
pub const MAX_CONDITIONS: usize = 32;

/// Longest filter text, in bytes: the limit the `OData` extractor of the
/// platform applies (`toolkit::api::odata::MAX_FILTER_LEN`). Search reads
/// its query by hand, so the limit is applied here.
pub const MAX_FILTER_BYTES: usize = 8 * 1024;

/// Deepest nesting of a filter: brackets inside brackets, and `not` in
/// front of `not`. The parser calls itself once per level, so text that
/// nests thousands of levels could use up the stack of the thread; a
/// filter of [`MAX_CONDITIONS`] conditions never needs more than this.
pub const MAX_FILTER_DEPTH: usize = 32;

/// Most nodes of a parsed filter: the limit of the platform
/// (`toolkit::api::odata::MAX_NODES`).
const MAX_FILTER_NODES: usize = 2000;

/// A field a filter may name.
///
/// This is the one table of the fields of a search. The `OpenAPI` document
/// is made from it ([`FilterField`]), and the filter of a request is
/// checked against it by the parser of the platform, so the two cannot
/// say different things.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Field {
    /// `state`: a state name.
    State,
    /// `queue`: the GTS identifier of a queue.
    Queue,
    /// `type`: the GTS identifier of a task type.
    Type,
    /// `urgency`: an urgency name.
    Urgency,
    /// `priority`: a number; lower runs first.
    Priority,
    /// `assignee`: the name of the worker that holds the task.
    Assignee,
    /// `created_at`: a time.
    CreatedAt,
}

impl Field {
    /// The name in a filter.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Queue => "queue",
            Self::Type => "type",
            Self::Urgency => "urgency",
            Self::Priority => "priority",
            Self::Assignee => "assignee",
            Self::CreatedAt => "created_at",
        }
    }

    /// Whether values of the field have an order a filter may use.
    fn ordered(self) -> bool {
        matches!(self, Self::Priority | Self::CreatedAt)
    }
}

/// What a field without an order can be compared with.
const EQUALITY: &[FilterOp] = &[FilterOp::Eq, FilterOp::Ne, FilterOp::In];

/// What a field with an order can be compared with.
const ORDERING: &[FilterOp] = &[
    FilterOp::Eq,
    FilterOp::Ne,
    FilterOp::Gt,
    FilterOp::Ge,
    FilterOp::Lt,
    FilterOp::Le,
    FilterOp::In,
];

impl FilterField for Field {
    const FIELDS: &'static [Self] = &[
        Self::State,
        Self::Queue,
        Self::Type,
        Self::Urgency,
        Self::Priority,
        Self::Assignee,
        Self::CreatedAt,
    ];

    fn name(&self) -> &'static str {
        Self::name(*self)
    }

    // A field has the one name the document offers: no other case, and
    // no path in front of it.
    fn from_name(name: &str) -> Option<Self> {
        Self::FIELDS
            .iter()
            .copied()
            .find(|field| field.name() == name)
    }

    fn kind(&self) -> FieldKind {
        match self {
            Self::Priority => FieldKind::I64,
            Self::CreatedAt => FieldKind::DateTimeUtc,
            _ => FieldKind::String,
        }
    }

    fn published_ops(&self) -> Option<&'static [FilterOp]> {
        Some(if self.ordered() { ORDERING } else { EQUALITY })
    }

    // A task that nobody holds has no assignee.
    fn nullable(&self) -> bool {
        matches!(self, Self::Assignee)
    }

    // A search is sorted by the time a task was created or ended, see
    // [`order_of`]; no field of a filter is a sort key of the platform.
    fn orderable(&self) -> bool {
        false
    }
}

/// How a field is compared.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Equal.
    Eq,
    /// Not equal.
    Ne,
    /// Greater.
    Gt,
    /// Greater or equal.
    Ge,
    /// Less.
    Lt,
    /// Less or equal.
    Le,
}

/// A value a field is compared with, in its stored form.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operand {
    /// The code of a state or an urgency.
    Code(i16),
    /// A registry reference.
    Id(Uuid),
    /// A number.
    Number(i32),
    /// A text. For `queue` and `type`: the GTS identifier, until
    /// [`Filter::bind`] replaces it by the registry reference.
    Text(String),
    /// A time.
    Time(OffsetDateTime),
    /// No value.
    Null,
}

/// The filter of a search.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    /// Every task.
    All,
    /// Both.
    And(Box<Filter>, Box<Filter>),
    /// One of the two.
    Or(Box<Filter>, Box<Filter>),
    /// Not this.
    Not(Box<Filter>),
    /// One comparison.
    Compare {
        /// The field.
        field: Field,
        /// The comparison.
        op: Op,
        /// The value.
        operand: Operand,
    },
    /// One of several values.
    In {
        /// The field.
        field: Field,
        /// The values.
        operands: Vec<Operand>,
    },
}

fn refused(problem: impl Into<String>) -> DomainError {
    DomainError::invalid("filter", problem)
}

impl Filter {
    /// The one task type every task of the search must have: the filter
    /// is `type eq '…'`, alone or joined to other conditions by `and`.
    /// `None` when the filter names no type this way, or names two.
    #[must_use]
    pub fn only_type(&self) -> Option<&str> {
        match self {
            Self::Compare {
                field: Field::Type,
                op: Op::Eq,
                operand: Operand::Text(name),
            } => Some(name),
            Self::And(left, right) => match (left.only_type(), right.only_type()) {
                (Some(name), None) | (None, Some(name)) => Some(name),
                (Some(left), Some(right)) if left == right => Some(left),
                _ => None,
            },
            _ => None,
        }
    }
}

fn operand(field: Field, value: &Value) -> Result<Operand, DomainError> {
    let wrong = || {
        refused(format!(
            "`{}` cannot be compared with a {value}",
            field.name()
        ))
    };
    Ok(match (field, value) {
        // Which field can be without a value is said once, in the table.
        (field, Value::Null) if field.nullable() => Operand::Null,
        (Field::State, Value::String(name)) => {
            let code = TaskState::parse(name)
                .code()
                .ok_or_else(|| refused(format!("`{name}` is not a state")))?;
            Operand::Code(i16::from(code))
        }
        (Field::Urgency, Value::String(name)) => {
            let code = Urgency::parse(name)
                .code()
                .ok_or_else(|| refused(format!("`{name}` is not an urgency")))?;
            Operand::Code(i16::from(code))
        }
        (Field::Queue | Field::Type | Field::Assignee, Value::String(text)) => {
            Operand::Text(text.clone())
        }
        (Field::Priority, Value::Number(number)) => Operand::Number(
            number
                .to_string()
                .parse()
                .map_err(|_| refused("`priority` must be a whole number"))?,
        ),
        (Field::CreatedAt, Value::DateTime(at)) => {
            let nanos = at.timestamp_nanos_opt().ok_or_else(wrong)?;
            Operand::Time(
                OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos))
                    .map_err(|_| wrong())?,
            )
        }
        _ => return Err(wrong()),
    })
}

fn compare_of(op: FilterOp) -> Option<Op> {
    Some(match op {
        FilterOp::Eq => Op::Eq,
        FilterOp::Ne => Op::Ne,
        FilterOp::Gt => Op::Gt,
        FilterOp::Ge => Op::Ge,
        FilterOp::Lt => Op::Lt,
        FilterOp::Le => Op::Le,
        _ => return None,
    })
}

/// What the platform said about a filter it does not take, in the words
/// of a search where the engine has better ones.
fn unreadable(error: &FilterError) -> DomainError {
    match error {
        FilterError::UnknownField(name) => refused(format!("`{name}` is not a field of a search")),
        other => refused(other.to_string()),
    }
}

/// Turns the filter the platform checked into the conditions of a search.
///
/// Which fields there are, which comparisons a field takes and which field
/// can be compared with `null` was decided before, by the table of
/// [`Field`]. Left for this step: the values in their stored form, and
/// the number of conditions.
fn convert(node: &FilterNode<Field>, budget: &mut usize) -> Result<Filter, DomainError> {
    Ok(match node {
        FilterNode::Composite { op, children } => {
            let mut all: Option<Filter> = None;
            for child in children {
                let next = convert(child, budget)?;
                all = Some(match all {
                    None => next,
                    Some(before) if *op == FilterOp::Or => {
                        Filter::Or(Box::new(before), Box::new(next))
                    }
                    Some(before) => Filter::And(Box::new(before), Box::new(next)),
                });
            }
            all.ok_or_else(|| refused("a filter is made of comparisons"))?
        }
        FilterNode::Not(inner) => Filter::Not(Box::new(convert(inner, budget)?)),
        FilterNode::Binary { field, op, value } => {
            spend(budget, 1)?;
            let compare = compare_of(*op).ok_or_else(|| {
                refused(format!("`{}` cannot be compared with `{op}`", field.name()))
            })?;
            Filter::Compare {
                field: *field,
                op: compare,
                operand: operand(*field, value)?,
            }
        }
        FilterNode::InList { field, values } => {
            spend(budget, values.len().max(1))?;
            let operands = values
                .iter()
                .map(|value| operand(*field, value))
                .collect::<Result<Vec<_>, _>>()?;
            if operands.contains(&Operand::Null) {
                return Err(refused("`in` cannot hold null"));
            }
            Filter::In {
                field: *field,
                operands,
            }
        }
    })
}

/// Refuses filter text the parser must not be given: too long, or nested
/// too deep. This reads the text once and calls nothing, so it is safe for
/// any input; the parser is not.
///
/// Every place that hands the text of a caller to the parser of the
/// platform calls this first, the reader of a query in the REST layer
/// too.
///
/// # Errors
///
/// [`DomainError::Invalid`] for such a text.
pub fn check_shape(raw: &str) -> Result<(), DomainError> {
    if raw.len() > MAX_FILTER_BYTES {
        return Err(refused(format!(
            "is {} bytes long, above the limit of {MAX_FILTER_BYTES}",
            raw.len()
        )));
    }
    let too_deep = || {
        refused(format!(
            "is nested more than {MAX_FILTER_DEPTH} levels deep"
        ))
    };
    let mut in_text = false;
    let mut open = 0_usize;
    let mut nots = 0_usize;
    let mut word = String::new();
    // A space ends the last word, so `not` at the very end is counted too.
    for c in raw.chars().chain(std::iter::once(' ')) {
        if c == '\'' {
            // A doubled quote inside a text closes and opens it again,
            // which comes to the same.
            in_text = !in_text;
            word.clear();
            continue;
        }
        if in_text {
            continue;
        }
        if c.is_ascii_alphanumeric() || c == '_' {
            word.push(c);
            continue;
        }
        // The parser takes `not` for the operator wherever a word starts
        // with it, with a space after it or without: `notnot x` nests
        // twice. So every `not` a word starts with counts.
        let mut rest = word.as_str();
        while let Some(after) = rest.strip_prefix("not") {
            nots += 1;
            if nots > MAX_FILTER_DEPTH {
                return Err(too_deep());
            }
            rest = after;
        }
        word.clear();
        match c {
            '(' => {
                open += 1;
                if open > MAX_FILTER_DEPTH {
                    return Err(too_deep());
                }
            }
            ')' => open = open.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

fn spend(budget: &mut usize, cost: usize) -> Result<(), DomainError> {
    *budget = budget
        .checked_sub(cost)
        .ok_or_else(|| refused(format!("has more than {MAX_CONDITIONS} conditions")))?;
    Ok(())
}

impl Filter {
    /// Reads an `OData` `$filter`. No filter finds every task.
    ///
    /// With the filter comes its fingerprint, as the platform makes it
    /// for a cursor: a cursor of a search is good for the filter it was
    /// made with only. No filter has none.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for text that is no filter, a field a search
    /// does not know, a comparison a field does not allow, or a filter that
    /// is too large.
    pub fn read(raw: Option<&str>) -> Result<(Self, Option<String>), DomainError> {
        let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Ok((Self::All, None));
        };
        // Before the parser: it calls itself for every level of nesting.
        check_shape(raw)?;
        let parsed = toolkit_odata::parse_filter_string(raw)
            .map_err(|error| refused(format!("cannot be read: {error}")))?;
        if parsed.node_count() > MAX_FILTER_NODES {
            return Err(refused(format!(
                "has {} parts, above the limit of {MAX_FILTER_NODES}",
                parsed.node_count()
            )));
        }
        // Fields, comparisons and `null` are checked by the platform,
        // against the table the `OpenAPI` document is made from.
        let checked = convert_expr_to_filter_node::<Field>(parsed.as_expr())
            .map_err(|error| unreadable(&error))?;
        let mut budget = MAX_CONDITIONS;
        let filter = convert(&checked, &mut budget)?;
        Ok((
            filter,
            toolkit_odata::short_filter_hash(Some(parsed.as_expr())),
        ))
    }

    /// Reads an `OData` `$filter`, see [`Filter::read`].
    ///
    /// # Errors
    ///
    /// As [`Filter::read`].
    pub fn parse(raw: Option<&str>) -> Result<Self, DomainError> {
        Self::read(raw).map(|(filter, _)| filter)
    }

    /// The GTS identifiers of the queues and task types the filter names.
    #[must_use]
    pub fn names(&self) -> Vec<(Field, String)> {
        let mut found = Vec::new();
        self.collect(&mut found);
        found
    }

    fn collect(&self, found: &mut Vec<(Field, String)>) {
        let mut note = |field: Field, operand: &Operand| {
            if let (Field::Queue | Field::Type, Operand::Text(name)) = (field, operand) {
                found.push((field, name.clone()));
            }
        };
        match self {
            Self::All => {}
            Self::And(left, right) | Self::Or(left, right) => {
                left.collect(found);
                right.collect(found);
            }
            Self::Not(inner) => inner.collect(found),
            Self::Compare { field, operand, .. } => note(*field, operand),
            Self::In { field, operands } => {
                for operand in operands {
                    note(*field, operand);
                }
            }
        }
    }

    /// Replaces the names of queues and task types by their registry
    /// references. A name the registry does not know matches no task.
    #[must_use]
    pub fn bind(self, references: &HashMap<String, Uuid>) -> Self {
        let bound = |field: Field, operand: Operand| match (field, operand) {
            (Field::Queue | Field::Type, Operand::Text(name)) => {
                Operand::Id(references.get(&name).copied().unwrap_or(Uuid::nil()))
            }
            (_, operand) => operand,
        };
        match self {
            Self::All => Self::All,
            Self::And(left, right) => Self::And(
                Box::new(left.bind(references)),
                Box::new(right.bind(references)),
            ),
            Self::Or(left, right) => Self::Or(
                Box::new(left.bind(references)),
                Box::new(right.bind(references)),
            ),
            Self::Not(inner) => Self::Not(Box::new(inner.bind(references))),
            Self::Compare { field, op, operand } => Self::Compare {
                field,
                op,
                operand: bound(field, operand),
            },
            Self::In { field, operands } => Self::In {
                field,
                operands: operands
                    .into_iter()
                    .map(|operand| bound(field, operand))
                    .collect(),
            },
        }
    }
}

/// The creation-time range of a search.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// Ended tasks created before this time are not read.
    pub ended_from: OffsetDateTime,
    /// The start the caller asked for; it limits unfinished tasks too.
    pub from: Option<OffsetDateTime>,
    /// The end the caller asked for.
    pub to: Option<OffsetDateTime>,
}

impl Window {
    /// The window of a search at `now`. Without a start, ended tasks are
    /// read for the default number of days; unfinished tasks are always
    /// found.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for a range that ends before it starts or
    /// is wider than `max_days`. A `max_days` of zero is no limit.
    pub fn new(
        from: Option<OffsetDateTime>,
        to: Option<OffsetDateTime>,
        now: OffsetDateTime,
        default_days: u32,
        max_days: u32,
    ) -> Result<Self, DomainError> {
        let end = to.unwrap_or(now);
        // A start the calendar cannot hold is the start of time.
        let ended_from = from.unwrap_or_else(|| {
            end.checked_sub(time::Duration::days(i64::from(default_days)))
                .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        });
        if ended_from > end {
            return Err(DomainError::invalid("from", "must not be after `to`"));
        }
        if max_days > 0 && end - ended_from > time::Duration::days(i64::from(max_days)) {
            return Err(DomainError::invalid(
                "from",
                format!("the time range must not be wider than {max_days} days"),
            ));
        }
        Ok(Self {
            ended_from,
            from,
            to,
        })
    }
}

/// Where a page of a search starts.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cursor {
    /// After this task, in creation order.
    Created(Uuid),
    /// After this task, in the order of finish times.
    Finished(OffsetDateTime, Uuid),
}

/// The sort order of a search as the platform writes it: the key of the
/// order, and the task id that breaks a tie, both newest first.
pub fn order_by(order: SearchOrder) -> ODataOrderBy {
    let key = |field: &str| OrderKey {
        field: field.to_owned(),
        dir: SortDir::Desc,
    };
    let first = match order {
        SearchOrder::FinishedDesc => ORDER_BY_FINISH,
        _ => ORDER_BY_CREATION,
    };
    ODataOrderBy(vec![key(first), key(ORDER_TIEBREAKER)])
}

/// The `$orderby` key of the order by creation time.
pub const ORDER_BY_CREATION: &str = "created_at";

/// The `$orderby` key of the order by the time a task ended.
pub const ORDER_BY_FINISH: &str = "terminal_at";

/// The key the engine adds to every order, so that a cursor is exact.
const ORDER_TIEBREAKER: &str = "id";

/// The sort order a `$orderby` asks for. No key is the order by creation.
///
/// A search has the two orders an index serves, both newest first. The
/// tiebreaker may be named after the key, as the engine adds it itself.
///
/// # Errors
///
/// [`DomainError::Invalid`] for any other key, and for an ascending
/// order, which is not built yet (`FEATURE_NOT_AVAILABLE`).
pub fn order_of(asked: &ODataOrderBy) -> Result<SearchOrder, DomainError> {
    let allowed = || {
        DomainError::invalid(
            "$orderby",
            format!("must be `{ORDER_BY_CREATION} desc` or `{ORDER_BY_FINISH} desc`"),
        )
    };
    let key = match asked.0.as_slice() {
        [] => return Ok(SearchOrder::CreatedDesc),
        [key] => key,
        [key, tie] if tie.field == ORDER_TIEBREAKER && tie.dir == key.dir => key,
        _ => return Err(allowed()),
    };
    let order = match key.field.as_str() {
        ORDER_BY_CREATION => SearchOrder::CreatedDesc,
        ORDER_BY_FINISH => SearchOrder::FinishedDesc,
        _ => return Err(allowed()),
    };
    if key.dir == SortDir::Asc {
        return Err(DomainError::not_available("$orderby", "an ascending order"));
    }
    Ok(order)
}

impl Cursor {
    /// The text a client passes back: a cursor of the platform
    /// ([`CursorV1`]), so that the platform's reader of a query takes it.
    /// `fingerprint` is that of the filter the page was read with.
    ///
    /// # Errors
    ///
    /// [`DomainError::Internal`] when the cursor cannot be written. Its
    /// parts are texts and a number, so this is not expected; a page
    /// with a cursor nobody can read back would be worse than an error.
    pub fn encode(&self, fingerprint: Option<&str>) -> Result<String, DomainError> {
        let (order, keys) = match self {
            Self::Created(id) => (SearchOrder::CreatedDesc, vec![id.simple().to_string()]),
            Self::Finished(at, id) => (
                SearchOrder::FinishedDesc,
                vec![
                    at.unix_timestamp_nanos().to_string(),
                    id.simple().to_string(),
                ],
            ),
        };
        CursorV1 {
            k: keys,
            o: SortDir::Desc,
            s: order_by(order).to_signed_tokens(),
            f: fingerprint.map(str::to_owned),
            d: FORWARD.to_owned(),
        }
        .encode()
        .map_err(|error| DomainError::Internal(format!("a cursor of a search: {error}")))
    }

    /// The sort order of the search a cursor was made for.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for a text the engine did not make.
    pub fn order_of(text: &str) -> Result<SearchOrder, DomainError> {
        let cursor = CursorV1::decode(text).map_err(|_| invalid_cursor())?;
        [SearchOrder::CreatedDesc, SearchOrder::FinishedDesc]
            .into_iter()
            .find(|order| order_by(*order).equals_signed_tokens(&cursor.s))
            .ok_or_else(invalid_cursor)
    }

    /// Reads a cursor of a search in `order`, with the filter of the
    /// given fingerprint.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for a text the engine did not make, a
    /// cursor of the other sort order, or one of a search with another
    /// filter.
    pub fn decode(
        text: &str,
        order: SearchOrder,
        fingerprint: Option<&str>,
    ) -> Result<Self, DomainError> {
        let cursor = CursorV1::decode(text).map_err(|_| invalid_cursor())?;
        // A search pages forward, newest first.
        if cursor.d != FORWARD || cursor.o != SortDir::Desc {
            return Err(invalid_cursor());
        }
        toolkit_odata::validate_cursor_against(&cursor, &order_by(order), fingerprint).map_err(
            |error| match error {
                toolkit_odata::Error::FilterMismatch => DomainError::invalid_with(
                    "cursor",
                    "belongs to a search with another filter",
                    "FILTER_MISMATCH",
                ),
                _ => DomainError::invalid_with(
                    "cursor",
                    "belongs to a search in another order",
                    "ORDER_MISMATCH",
                ),
            },
        )?;
        let id = |text: &String| Uuid::parse_str(text).map_err(|_| invalid_cursor());
        match (order, cursor.k.as_slice()) {
            (SearchOrder::FinishedDesc, [at, task]) => {
                // A task ended after 1970 and before the year 2262: a
                // time outside is not one of the engine, and a database
                // may not take it in a comparison.
                let nanos: i64 = at.parse().map_err(|_| invalid_cursor())?;
                if nanos < 0 {
                    return Err(invalid_cursor());
                }
                let nanos = i128::from(nanos);
                Ok(Self::Finished(
                    OffsetDateTime::from_unix_timestamp_nanos(nanos)
                        .map_err(|_| invalid_cursor())?,
                    id(task)?,
                ))
            }
            (SearchOrder::CreatedDesc, [task]) => Ok(Self::Created(id(task)?)),
            _ => Err(invalid_cursor()),
        }
    }
}

/// The direction of a cursor that reads on.
const FORWARD: &str = "fwd";

/// The answer to a text that is no cursor of a search, with the reason
/// code the reader of a query of the platform gives for one.
fn invalid_cursor() -> DomainError {
    DomainError::invalid_with("cursor", "is not a valid cursor", "INVALID_CURSOR")
}

/// One search, ready to run.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPlan {
    /// The filter, with registry references.
    pub filter: Filter,
    /// The time range.
    pub window: Window,
    /// `true` for the order of finish times: ended tasks only.
    pub by_finish: bool,
    /// Where the page starts.
    pub cursor: Option<Cursor>,
    /// Most tasks to read.
    pub limit: u64,
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod search_tests;

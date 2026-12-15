//! Batch evaluation: the `AuthZEN` Access Evaluations API (§7).
//!
//! A batch carries many independent evaluations in one call. Top-level
//! `subject`, `action`, `resource` and `context` are defaults for items that
//! omit the same key; a key present in an item replaces the default as a whole.
//! The defaults are kept once: [`EvaluationBatchRequest::validate`] checks that
//! every item resolves without copying anything, and
//! [`EvaluationBatchRequest::requests`] builds each item's complete
//! [`EvaluationRequest`] only when it is evaluated. Result `i` of a batch is the
//! result of `evaluate` on resolved item `i`.
//!
//! Every entry of an [`EvaluationBatchResponse`] is an actual PDP decision. A
//! technical failure fails the whole batch, and a denial carries its own
//! `deny_reason.error_code`. Consumers convert a response with
//! [`EvaluationBatchResponse::into_results`], the fail-closed conversion that
//! checks the shape the semantic allows before any result is trusted.
//!
//! See `docs/arch/authorization/DESIGN.md` (Batch Evaluation) and ADR 0006.

use serde::{Deserialize, Serialize};
use toolkit_canonical_errors::{CanonicalError, resource_error};

use crate::models::{
    Action, EvaluationRequest, EvaluationRequestContext, EvaluationResponse, Resource, Subject,
};

#[resource_error(toolkit_canonical_errors::gts_id!("cf.core.authz_resolver.evaluation_batch.v1~"))]
struct EvaluationBatchProblem;

/// How many items of a batch the PDP evaluates (`AuthZEN` §7.1.2.1).
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EvaluationsSemantic {
    /// Evaluate every item; one result per item (default).
    #[default]
    ExecuteAll,
    /// Evaluate items in order and stop after the first denied item. The
    /// response is the evaluated prefix; later items have no result.
    DenyOnFirstDeny,
    // `permit_on_first_permit` is deferred (see DESIGN.md, Evaluation semantics):
    // a permit can carry constraints that exclude the target.
}

impl EvaluationsSemantic {
    /// Whether evaluation stops after `response` under this semantic.
    #[must_use]
    pub fn stops_after(self, response: &EvaluationResponse) -> bool {
        match self {
            Self::ExecuteAll => false,
            Self::DenyOnFirstDeny => !response.decision,
        }
    }
}

/// Batch-wide options of an [`EvaluationBatchRequest`].
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    utoipa::ToSchema,
)]
#[non_exhaustive]
pub struct EvaluationBatchOptions {
    /// Evaluation semantic; `execute_all` when absent.
    #[serde(default)]
    pub evaluations_semantic: EvaluationsSemantic,
}

impl EvaluationBatchOptions {
    /// Select the evaluation semantic.
    #[must_use]
    pub fn with_semantic(mut self, semantic: EvaluationsSemantic) -> Self {
        self.evaluations_semantic = semantic;
        self
    }

    /// Whether these are the default options (omitted from the wire).
    #[must_use]
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde `skip_serializing_if` passes a reference"
    )]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// One evaluation of a batch; each absent key is taken from the request's
/// default. A key is either omitted or set: an explicit `null` is rejected.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
pub struct EvaluationBatchItem {
    /// The subject; replaces the default subject as a whole.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null"
    )]
    #[schema(value_type = Subject)]
    #[schemars(with = "Subject")]
    pub subject: Option<Subject>,
    /// The action; replaces the default action as a whole.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null"
    )]
    #[schema(value_type = Action)]
    #[schemars(with = "Action")]
    pub action: Option<Action>,
    /// The resource; replaces the default resource as a whole.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null"
    )]
    #[schema(value_type = Resource)]
    #[schemars(with = "Resource")]
    pub resource: Option<Resource>,
    /// The context; replaces the default context as a whole (no field merging).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null"
    )]
    #[schema(value_type = EvaluationRequestContext)]
    #[schemars(with = "EvaluationRequestContext")]
    pub context: Option<EvaluationRequestContext>,
}

/// Batch evaluation request (`AuthZEN` Access Evaluations API).
///
/// Each default is either omitted or set: an explicit `null` is rejected.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
pub struct EvaluationBatchRequest {
    /// Default subject for items that omit `subject`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null"
    )]
    #[schema(value_type = Subject)]
    #[schemars(with = "Subject")]
    pub subject: Option<Subject>,
    /// Default action for items that omit `action`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null"
    )]
    #[schema(value_type = Action)]
    #[schemars(with = "Action")]
    pub action: Option<Action>,
    /// Default resource for items that omit `resource`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null"
    )]
    #[schema(value_type = Resource)]
    #[schemars(with = "Resource")]
    pub resource: Option<Resource>,
    /// Default context for items that omit `context`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null"
    )]
    #[schema(value_type = EvaluationRequestContext)]
    #[schemars(with = "EvaluationRequestContext")]
    pub context: Option<EvaluationRequestContext>,
    /// The evaluations, at least one; an empty list is rejected with `400`.
    /// Decoding stops past [`MAX_BATCH_ITEMS`], so an oversized array never
    /// allocates in full.
    #[schema(min_items = 1, max_items = 1000)]
    #[schemars(length(min = 1, max = 1000))]
    #[serde(deserialize_with = "deserialize_bounded_items")]
    pub evaluations: Vec<EvaluationBatchItem>,
    /// Batch options; omitted from the wire when they equal the default.
    #[serde(default, skip_serializing_if = "EvaluationBatchOptions::is_default")]
    pub options: EvaluationBatchOptions,
}

/// Hard upper bound on the items of one batch, enforced while decoding. A
/// resolver's configured item limit may be lower, never higher.
pub const MAX_BATCH_ITEMS: usize = 1000;

/// Deserializes an optional key that may be omitted (`#[serde(default)]`
/// gives `None`) but not set to `null`: a `null` would otherwise read as an
/// omitted key and silently inherit the batch default.
fn reject_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)?
        .map(Some)
        .ok_or_else(|| {
            serde::de::Error::custom("`null` is not allowed; omit the key to use the batch default")
        })
}

fn deserialize_bounded_items<'de, D>(deserializer: D) -> Result<Vec<EvaluationBatchItem>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Bounded;

    impl<'de> serde::de::Visitor<'de> for Bounded {
        type Value = Vec<EvaluationBatchItem>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "an array of at most {MAX_BATCH_ITEMS} evaluations")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_BATCH_ITEMS));
            while let Some(item) = seq.next_element()? {
                if items.len() == MAX_BATCH_ITEMS {
                    return Err(serde::de::Error::invalid_length(MAX_BATCH_ITEMS + 1, &self));
                }
                items.push(item);
            }
            Ok(items)
        }
    }

    deserializer.deserialize_seq(Bounded)
}

impl EvaluationBatchRequest {
    /// A batch of complete requests, with no defaults.
    #[must_use]
    pub fn from_requests(requests: Vec<EvaluationRequest>, semantic: EvaluationsSemantic) -> Self {
        Self {
            subject: None,
            action: None,
            resource: None,
            context: None,
            evaluations: requests
                .into_iter()
                .map(|r| EvaluationBatchItem {
                    subject: Some(r.subject),
                    action: Some(r.action),
                    resource: Some(r.resource),
                    context: Some(r.context),
                })
                .collect(),
            options: EvaluationBatchOptions::default().with_semantic(semantic),
        }
    }

    /// The evaluation semantic (`options.evaluations_semantic`).
    #[must_use]
    pub fn semantic(&self) -> EvaluationsSemantic {
        self.options.evaluations_semantic
    }

    /// Checks that the batch is not empty, holds at most `max_items` items,
    /// and that every item resolves: each of `subject`, `action`, `resource`
    /// and `context` is set on the item or supplied by a default. Copies
    /// nothing.
    ///
    /// `max_items` bounds the number of items, counted before defaults are
    /// applied; `None` applies no bound beyond [`MAX_BATCH_ITEMS`] at decoding.
    ///
    /// # Errors
    ///
    /// [`BatchRequestError`] (`400` once converted into a [`CanonicalError`]);
    /// no item is evaluated then.
    pub fn validate(&self, max_items: Option<usize>) -> Result<(), BatchRequestError> {
        if self.evaluations.is_empty() {
            return Err(BatchRequestError::Empty);
        }
        if let Some(max) = max_items
            && self.evaluations.len() > max
        {
            return Err(BatchRequestError::TooManyItems {
                max,
                got: self.evaluations.len(),
            });
        }
        for (index, item) in self.evaluations.iter().enumerate() {
            for (key, resolves) in [
                ("subject", item.subject.is_some() || self.subject.is_some()),
                ("action", item.action.is_some() || self.action.is_some()),
                (
                    "resource",
                    item.resource.is_some() || self.resource.is_some(),
                ),
                ("context", item.context.is_some() || self.context.is_some()),
            ] {
                if !resolves {
                    return Err(BatchRequestError::MissingKey { index, key });
                }
            }
        }
        Ok(())
    }

    /// Lazily builds each item's complete [`EvaluationRequest`], in order: a
    /// key set on the item replaces the default as a whole. Only the item
    /// being built holds copies of the defaults it inherits, so callers that
    /// pull items as they evaluate them never copy the defaults into every
    /// item at once.
    ///
    /// Each entry is `Err` exactly where [`Self::validate`] reports a missing
    /// key.
    pub fn requests(
        &self,
    ) -> impl Iterator<Item = Result<EvaluationRequest, BatchRequestError>> + '_ {
        self.evaluations.iter().enumerate().map(|(index, item)| {
            Ok(EvaluationRequest {
                subject: pick(
                    item.subject.as_ref(),
                    self.subject.as_ref(),
                    index,
                    "subject",
                )?,
                action: pick(item.action.as_ref(), self.action.as_ref(), index, "action")?,
                resource: pick(
                    item.resource.as_ref(),
                    self.resource.as_ref(),
                    index,
                    "resource",
                )?,
                context: pick(
                    item.context.as_ref(),
                    self.context.as_ref(),
                    index,
                    "context",
                )?,
            })
        })
    }
}

fn pick<T: Clone>(
    item: Option<&T>,
    default: Option<&T>,
    index: usize,
    key: &'static str,
) -> Result<T, BatchRequestError> {
    item.or(default)
        .cloned()
        .ok_or(BatchRequestError::MissingKey { index, key })
}

/// Why a batch request is invalid. Converts into the `InvalidArgument`
/// (`400`) returned to the caller, with one field violation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BatchRequestError {
    /// The batch has no items.
    #[error("a batch must contain at least one evaluation")]
    Empty,
    /// The batch has more items than the item limit.
    #[error("a batch may contain at most {max} evaluations, got {got}")]
    TooManyItems { max: usize, got: usize },
    /// An item lacks a key and the request has no default for it.
    #[error("evaluation {index} has no `{key}` and the request has no default `{key}`")]
    MissingKey { index: usize, key: &'static str },
}

impl From<BatchRequestError> for CanonicalError {
    fn from(e: BatchRequestError) -> Self {
        let (field, description, reason) = match e {
            BatchRequestError::Empty => (
                "evaluations".to_owned(),
                "a batch must contain at least one evaluation".to_owned(),
                "EMPTY_BATCH",
            ),
            BatchRequestError::TooManyItems { max, got } => (
                "evaluations".to_owned(),
                format!("a batch may contain at most {max} evaluations, got {got}"),
                "BATCH_TOO_LARGE",
            ),
            BatchRequestError::MissingKey { index, key } => (
                format!("evaluations[{index}].{key}"),
                format!("evaluation {index} has no `{key}` and the request has no default `{key}`"),
                "MISSING_EVALUATION_FIELD",
            ),
        };
        EvaluationBatchProblem::invalid_argument()
            .with_field_violation(field, description, reason)
            .create()
    }
}

/// Batch evaluation response: one entry per evaluated item, in request order.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, utoipa::ToSchema)]
pub struct EvaluationBatchResponse {
    /// PDP decisions for the evaluated prefix of the request items.
    pub evaluations: Vec<EvaluationResponse>,
}

impl EvaluationBatchResponse {
    /// Fail-closed conversion used by every SDK consumer of batch results.
    ///
    /// Returns the decisions for the evaluated prefix of the `expected` request
    /// items, in request order: result `i` answers item `i`. `execute_all`
    /// returns all `expected`. `deny_on_first_deny` may return fewer, ending
    /// in a denial; items from `len()` on were not evaluated and have no
    /// decision, which is never an allow.
    ///
    /// # Errors
    ///
    /// `Internal` when the results do not have the shape `semantic` allows for
    /// `expected` items, or a denial lacks `deny_reason.error_code`.
    pub fn into_results(
        self,
        expected: usize,
        semantic: EvaluationsSemantic,
    ) -> Result<Vec<EvaluationResponse>, CanonicalError> {
        check_batch_results(&self.evaluations, expected, semantic)
            .map_err(|e| malformed_results(&e))?;
        Ok(self.evaluations)
    }
}

/// The `Internal` error for batch results that break the batch contract.
pub(crate) fn malformed_results(e: &BatchResultsError) -> CanonicalError {
    CanonicalError::internal(format!("malformed batch evaluation response: {e}")).create()
}

/// Why a list of batch results does not match its request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BatchResultsError {
    /// `execute_all` must return exactly one result per item.
    #[error("execute_all expects {expected} results, got {actual}")]
    CountMismatch { expected: usize, actual: usize },
    /// `deny_on_first_deny` returned no result or more results than items.
    #[error("deny_on_first_deny expects 1..={items} results, got {results}")]
    ResultCountOutOfRange { items: usize, results: usize },
    /// `deny_on_first_deny` continued after a denial.
    #[error("result {index} is a denial but evaluation continued after it")]
    ContinuedAfterDeny { index: usize },
    /// `deny_on_first_deny` stopped early without a denial.
    #[error("evaluation stopped after result {index}, which is not a denial")]
    StoppedWithoutDeny { index: usize },
    /// A denial without `deny_reason.error_code`.
    #[error("result {index} is a denial without deny_reason.error_code")]
    DenialWithoutErrorCode { index: usize },
}

/// Checks that `results` have the shape `semantic` allows for `expected`
/// request items and that every denial carries `deny_reason.error_code`.
///
/// Shared by the resolver (before it answers) and by
/// [`EvaluationBatchResponse::into_results`] (before a consumer trusts the
/// answer).
///
/// # Errors
///
/// The first violation found.
pub fn check_batch_results(
    results: &[EvaluationResponse],
    expected: usize,
    semantic: EvaluationsSemantic,
) -> Result<(), BatchResultsError> {
    let actual = results.len();
    match semantic {
        EvaluationsSemantic::ExecuteAll => {
            if actual != expected {
                return Err(BatchResultsError::CountMismatch { expected, actual });
            }
        }
        EvaluationsSemantic::DenyOnFirstDeny => {
            if actual > expected || (actual == 0 && expected > 0) {
                return Err(BatchResultsError::ResultCountOutOfRange {
                    items: expected,
                    results: actual,
                });
            }
            let last = actual.saturating_sub(1);
            if let Some(index) = results[..last].iter().position(|r| !r.decision) {
                return Err(BatchResultsError::ContinuedAfterDeny { index });
            }
            if actual < expected && results.get(last).is_some_and(|r| r.decision) {
                return Err(BatchResultsError::StoppedWithoutDeny { index: last });
            }
        }
    }
    if let Some(index) = results.iter().position(|r| {
        !r.decision
            && r.context
                .deny_reason
                .as_ref()
                .is_none_or(|reason| reason.error_code.is_empty())
    }) {
        return Err(BatchResultsError::DenialWithoutErrorCode { index });
    }
    Ok(())
}

mod _api_dto_markers {
    use super::{EvaluationBatchRequest, EvaluationBatchResponse};
    use toolkit::api::api_dto::{RequestApiDto, ResponseApiDto};

    impl RequestApiDto for EvaluationBatchRequest {}
    impl ResponseApiDto for EvaluationBatchResponse {}
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "batch_tests.rs"]
mod batch_tests;

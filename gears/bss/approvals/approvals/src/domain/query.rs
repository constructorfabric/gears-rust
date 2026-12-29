//! List and counts parameters. `$orderby` beside a cursor is refused before the cursor is read.

use std::collections::BTreeMap;

use bss_approvals_sdk::{Order, SortField, SortKey, SourceNarrowing};
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::Error as ODataError;
use toolkit_odata::SortDir;
use toolkit_odata::errors::OdataError;
use uuid::Uuid;

use super::cursor;

/// Default page size.
pub const DEFAULT_LIMIT: u32 = 50;
/// The largest page the inbox asks for.
pub const MAX_LIMIT: u32 = 200;
/// The longest `q` the list and the counts take, in characters, after trimming. A longer one is
/// 400 `INVALID_QUERY_PARAMS` on `q`.
pub const MAX_Q_CHARS: usize = 200;

/// The list query, after the HTTP layer has parsed it.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, Default)]
pub struct ListParams {
    /// Unit state.
    pub state: Option<String>,
    /// Unit kind.
    pub kind: Option<String>,
    /// Referenced aggregate.
    pub ref_id: Option<Uuid>,
    /// Book alias. The source decides what it keeps.
    pub book_id: Option<Uuid>,
    /// Free-text search, as the caller sent it. [`narrowing_of`] trims it and checks its length.
    pub q: Option<String>,
    /// Page size. Absent means [`DEFAULT_LIMIT`].
    pub limit: Option<u64>,
    /// Continuation token.
    pub cursor: Option<String>,
    /// `$orderby`: `submitted_at` or `escalates_at`, with a direction. Absent means
    /// `submitted_at`, newest first.
    pub orderby: Option<String>,
    /// Absent means the live impact is read.
    pub impact: Option<bool>,
}

/// A list call the sources can answer.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone)]
pub struct PreparedList {
    /// The narrowing sent to every source.
    pub narrowing: SourceNarrowing,
    /// The sort of this page. A cursor carries its own.
    pub sort: SortField,
    /// The order of this page. A cursor carries its own.
    pub order: Order,
    /// Page size, clamped at [`MAX_LIMIT`].
    pub limit: u32,
    /// Whether sources fill `impact`.
    pub impact: bool,
    /// Identity of `narrowing`.
    pub hash: String,
    /// Per-source keys from the cursor. An absent source starts at `None`.
    pub keys: BTreeMap<String, Option<SortKey>>,
    /// Sources the cursor recorded as down. A continuation does not ask them.
    pub unavailable: Vec<String>,
}

/// Checks the list query and builds the call.
///
/// A cursor carries its sort and its order, so `$orderby` beside a cursor is refused: a
/// continuation cannot switch either, and a cursor cut under one sort is never read under another.
///
/// # Errors
/// 400 `ORDER_WITH_CURSOR`, `INVALID_QUERY_PARAMS` (on `q`), `INVALID_ORDERBY_FIELD`,
/// `INVALID_LIMIT`, `INVALID_CURSOR`, or `FILTER_MISMATCH`.
pub fn prepare_list(params: &ListParams) -> Result<PreparedList, CanonicalError> {
    if params.cursor.is_some() && params.orderby.is_some() {
        return Err(ODataError::OrderWithCursor.into());
    }
    let narrowing = narrowing_of(params)?;
    let hash = cursor::narrowing_hash(&narrowing);
    let limit = page_limit(params.limit)?;
    let (sort, order, keys, unavailable) = if let Some(token) = params.cursor.as_deref() {
        let decoded = cursor::decode(token)?;
        if decoded.narrowing_hash != hash {
            return Err(ODataError::FilterMismatch.into());
        }
        (
            decoded.sort,
            decoded.order,
            decoded.keys,
            decoded.unavailable,
        )
    } else {
        let (sort, order) = parse_order(params.orderby.as_deref())?;
        (sort, order, BTreeMap::new(), Vec::new())
    };
    Ok(PreparedList {
        narrowing,
        sort,
        order,
        limit,
        impact: params.impact.unwrap_or(true),
        hash,
        keys,
        unavailable,
    })
}

/// The narrowing the list and the counts send to every source. The counts take nothing else.
///
/// # Errors
/// 400 `INVALID_QUERY_PARAMS` on `q`, see [`search_text`].
pub fn narrowing_of(params: &ListParams) -> Result<SourceNarrowing, CanonicalError> {
    Ok(SourceNarrowing {
        state: params.state.clone(),
        kind: params.kind.clone(),
        ref_id: params.ref_id,
        book_id: params.book_id,
        q: search_text(params.q.as_deref())?,
    })
}

/// The caller's `q` as the sources get it: trimmed, and absent when nothing is left.
///
/// # Errors
/// 400 `INVALID_QUERY_PARAMS` on `q` when the trimmed text is longer than [`MAX_Q_CHARS`]
/// characters, or contains a NUL character.
pub fn search_text(raw: Option<&str>) -> Result<Option<String>, CanonicalError> {
    let Some(text) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    if text.chars().count() > MAX_Q_CHARS {
        return Err(OdataError::invalid_argument()
            .with_field_violation(
                "q",
                format!("q is longer than {MAX_Q_CHARS} characters"),
                "INVALID_QUERY_PARAMS",
            )
            .create());
    }
    // Postgres refuses U+0000 in a text parameter, which would surface as a storage failure and
    // a 500 for the whole list; it is never a useful search, so it is refused here.
    if text.contains('\u{0}') {
        return Err(OdataError::invalid_argument()
            .with_field_violation(
                "q",
                "q must not contain a NUL character",
                "INVALID_QUERY_PARAMS",
            )
            .create());
    }
    Ok(Some(text.to_owned()))
}

fn page_limit(raw: Option<u64>) -> Result<u32, CanonicalError> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_LIMIT);
    };
    if raw == 0 {
        return Err(ODataError::InvalidLimit.into());
    }
    let value = u32::try_from(raw).unwrap_or(MAX_LIMIT);
    Ok(value.min(MAX_LIMIT))
}

/// `$orderby` read: one key, `submitted_at` or `escalates_at`, with its direction. Absent or
/// empty is `submitted_at`, newest first.
fn parse_order(raw: Option<&str>) -> Result<(SortField, Order), CanonicalError> {
    let Some(raw) = raw else {
        return Ok((SortField::SubmittedAt, Order::Desc));
    };
    let parsed = toolkit::api::odata::parse_orderby(raw)?;
    let [key] = parsed.0.as_slice() else {
        if parsed.0.is_empty() {
            return Ok((SortField::SubmittedAt, Order::Desc));
        }
        return Err(ODataError::InvalidOrderByField(raw.to_owned()).into());
    };
    let sort = match key.field.as_str() {
        "submitted_at" => SortField::SubmittedAt,
        "escalates_at" => SortField::EscalatesAt,
        _ => return Err(ODataError::InvalidOrderByField(raw.to_owned()).into()),
    };
    let order = match key.dir {
        SortDir::Asc => Order::Asc,
        SortDir::Desc => Order::Desc,
    };
    Ok((sort, order))
}

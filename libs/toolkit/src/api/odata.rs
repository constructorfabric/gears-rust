use std::cell::Cell;

use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequestParts, Query};
use axum::http::Uri;
use axum::http::request::Parts;
use axum::http::uri::PathAndQuery;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde::de::value::{Error as ValueError, MapDeserializer, SeqDeserializer};
use serde::de::{DeserializeOwned, Deserializer, IntoDeserializer, Visitor};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::query::{QueryParams, from_query_string};
use toolkit_odata::errors::OdataError;
use toolkit_odata::{CursorV1, Error as ODataError, ODataOrderBy, OrderKey, SortDir};

// Re-export types from toolkit-odata for convenience and better DX
pub use toolkit_odata::ODataQuery;
// CursorV1 is available through the private import above for internal use

/// Wire binding for the `OData` query-parameter family.
///
/// This struct is the single place where `OData` query parameters are bound
/// off the URL: `toolkit-odata` operates on already-parsed values and does no
/// HTTP query parsing of its own.
#[derive(Deserialize, Default)]
pub struct ODataParams {
    #[serde(rename = "$filter")]
    pub filter: Option<String>,
    #[serde(rename = "$orderby")]
    pub orderby: Option<String>,
    #[serde(rename = "$select")]
    pub select: Option<String>,
    /// Page size. Accepted as `limit` or as the canonical `OData` spelling
    /// `$top` (OASIS `OData` 4.01 Part 2: URL Conventions, §5.1.6 "System
    /// Query Options $top and $skip") — both spellings fold onto this one
    /// slot, so a gear needs no per-endpoint handling to honor either.
    ///
    /// Sending both in one request is ambiguous and is rejected with
    /// `400 InvalidArgument` (serde reports the second spelling as a
    /// duplicate field).
    #[serde(alias = "$top")]
    pub limit: Option<u64>,
    /// Opaque keyset token from the previous page's `next_cursor`. Accepted
    /// as `cursor` or as `$skiptoken`, `OData`'s opaque continuation token
    /// for server-driven paging; both spellings fold onto this one slot.
    ///
    /// This is the platform's only pagination continuation. `$skip` — offset
    /// paging — is not supported and is rejected; see
    /// [`ACCEPTED_SYSTEM_QUERY_OPTIONS`].
    #[serde(alias = "$skiptoken")]
    pub cursor: Option<String>,
}

/// `OData` system query options this extractor binds, in the exact spelling
/// that binds.
///
/// Any other `$`-prefixed query key is rejected rather than ignored. OASIS
/// `OData` 4.01 Part 1: Protocol, §6.1 "Query Option Extensibility": a
/// service "MUST fail any request that contains unsupported `OData` query
/// options defined in the version of this specification supported by the
/// service", and SHOULD fail any option it does not understand. §6.1 also
/// reserves the `$` prefix for `OData`, so unprefixed keys stay out of
/// scope — those belong to the handler's own params struct, and policing
/// them is each gear's business.
pub const ACCEPTED_SYSTEM_QUERY_OPTIONS: [&str; 5] =
    ["$filter", "$orderby", "$select", "$top", "$skiptoken"];

/// Every system query option `OData` 4.01 defines, whether or not this
/// platform binds it (OASIS `OData` 4.01 Part 2: URL Conventions, §§5.1.2 —
/// 5.1.12).
///
/// Splits the two ways a `$` key can be refused: one of these is
/// *unsupported* and may become supported later, while a `$` key outside
/// this set is *unknown* — which is what a typo like `$filtre` should hear.
const ODATA_SYSTEM_QUERY_OPTIONS: [&str; 12] = [
    "$filter",
    "$expand",
    "$select",
    "$orderby",
    "$top",
    "$skip",
    "$count",
    "$search",
    "$format",
    "$compute",
    "$index",
    "$schemaversion",
];

/// Reason code carried by every unsupported-option violation.
const UNSUPPORTED_QUERY_PARAM: &str = "UNSUPPORTED_QUERY_PARAM";

pub const MAX_FILTER_LEN: usize = 8 * 1024;
pub const MAX_NODES: usize = 2000;
pub const MAX_ORDERBY_LEN: usize = 1024;
pub const MAX_ORDER_FIELDS: usize = 10;
pub const MAX_SELECT_LEN: usize = 2048;
pub const MAX_SELECT_FIELDS: usize = 100;

/// Build a canonical `InvalidArgument` keyed by the `$select` field.
fn select_invalid_arg(detail: impl Into<String>, reason: &'static str) -> CanonicalError {
    OdataError::invalid_argument()
        .with_field_violation("$select", detail, reason)
        .create()
}

/// Parse $select string into a list of field names.
/// Format: "field1, field2, field3, ..."
/// Field names are case-insensitive and whitespace is trimmed.
///
/// # Errors
/// Returns a `CanonicalError` if the select string is invalid. Axum renders it
/// via `IntoResponse for CanonicalError`; the `canonical_error_middleware`
/// fills `instance` / `trace_id` on the way out.
#[allow(clippy::result_large_err)]
pub fn parse_select(raw: &str) -> Result<Vec<String>, CanonicalError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(select_invalid_arg(
            "$select cannot be empty",
            "INVALID_SELECT",
        ));
    }

    if raw.len() > MAX_SELECT_LEN {
        return Err(select_invalid_arg("$select too long", "INVALID_SELECT"));
    }

    let fields: Vec<String> = raw
        .split(',')
        .map(|f| f.trim().to_lowercase())
        .filter(|f| !f.is_empty())
        .collect();

    if fields.is_empty() {
        return Err(select_invalid_arg(
            "$select must contain at least one field",
            "INVALID_SELECT",
        ));
    }

    if fields.len() > MAX_SELECT_FIELDS {
        return Err(select_invalid_arg(
            "$select contains too many fields",
            "INVALID_SELECT",
        ));
    }

    // Check for duplicate fields
    let mut seen = std::collections::HashSet::new();
    for field in &fields {
        if !seen.insert(field.clone()) {
            return Err(select_invalid_arg(
                format!("duplicate field in $select: {field}"),
                "INVALID_SELECT",
            ));
        }
    }

    Ok(fields)
}

/// Parse $orderby string into `ODataOrderBy`.
/// Format: "field1 [asc|desc], field2 [asc|desc], ..."
/// Default direction is asc if not specified.
///
/// # Errors
/// Returns `toolkit_odata::Error::InvalidOrderByField` if the orderby string is invalid.
pub fn parse_orderby(raw: &str) -> Result<ODataOrderBy, toolkit_odata::Error> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(ODataOrderBy::empty());
    }

    if raw.len() > MAX_ORDERBY_LEN {
        return Err(toolkit_odata::Error::InvalidOrderByField(
            "orderby too long".into(),
        ));
    }

    let mut keys = Vec::new();

    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }

        let tokens: Vec<&str> = part.split_whitespace().collect();
        let (field, dir) = match tokens.as_slice() {
            [field] | [field, "asc"] => (*field, SortDir::Asc),
            [field, "desc"] => (*field, SortDir::Desc),
            _ => {
                return Err(toolkit_odata::Error::InvalidOrderByField(format!(
                    "invalid orderby clause: {part}"
                )));
            }
        };

        if field.is_empty() {
            return Err(toolkit_odata::Error::InvalidOrderByField(
                "empty field name in orderby".into(),
            ));
        }

        keys.push(OrderKey {
            field: field.to_owned(),
            dir,
        });
    }

    if keys.len() > MAX_ORDER_FIELDS {
        return Err(toolkit_odata::Error::InvalidOrderByField(
            "too many order fields".into(),
        ));
    }

    Ok(ODataOrderBy(keys))
}

/// Build a canonical `InvalidArgument` for the `$filter` field.
fn filter_invalid_arg(detail: impl Into<String>, reason: &'static str) -> CanonicalError {
    OdataError::invalid_argument()
        .with_field_violation("$filter", detail, reason)
        .create()
}

/// Build a canonical `InvalidArgument` for an unspecified query parameter
/// (used for axum-level deserialization failures).
fn query_params_invalid_arg(detail: impl Into<String>) -> CanonicalError {
    OdataError::invalid_argument()
        .with_field_violation("query", detail, "INVALID_QUERY_PARAMS")
        .create()
}

/// Replacement hint appended to the violation description, so a caller who
/// sent a plausible option learns what to send instead of only that the
/// option is refused.
fn unsupported_option_hint(option: &str) -> &'static str {
    match option {
        "$skip" => {
            "this platform pages by cursor, not by offset: send the previous \
             page's `next_cursor` as `$skiptoken` (alias `cursor`)"
        }
        "$count" => {
            "a page carries no total: `PageInfo` is \
             `{next_cursor, prev_cursor, limit}`"
        }
        "$format" => {
            "responses are JSON: negotiate the media type with the `Accept` \
             header"
        }
        _ => "not implemented by this platform",
    }
}

/// Describe one rejected `$`-prefixed query key.
fn unsupported_option_detail(option: &str) -> String {
    let canonical = option.to_ascii_lowercase();
    if ACCEPTED_SYSTEM_QUERY_OPTIONS.contains(&canonical.as_str()) {
        // The option is supported, the spelling is not: binding is
        // case-sensitive, so honoring `$Top` would take a second code path.
        // Say which spelling binds instead of dropping the request.
        return format!("`{option}` binds only as `{canonical}`");
    }
    if ODATA_SYSTEM_QUERY_OPTIONS.contains(&canonical.as_str()) {
        return format!(
            "unsupported OData system query option `{option}`; {}",
            unsupported_option_hint(&canonical)
        );
    }
    format!(
        "unknown query option `{option}`; the `$` prefix is reserved for \
         OData system query options"
    )
}

/// Reject every `$`-prefixed query key this extractor does not bind.
///
/// Required by OASIS `OData` 4.01 Part 1: Protocol, §6.1 "Query Option
/// Extensibility" — see [`ACCEPTED_SYSTEM_QUERY_OPTIONS`]. Without this,
/// axum drops unclaimed query keys and the caller gets `200` with a result
/// set that ignored what they asked for: `?$skip=20` re-reads page one,
/// `?$filtre=…` returns the whole unfiltered collection.
///
/// Every offending option is reported in one response so a caller fixes
/// them in one round trip.
///
/// # Errors
/// Returns a canonical `InvalidArgument` (`400`) carrying one
/// `UNSUPPORTED_QUERY_PARAM` field violation per offending key, in wire
/// order.
#[allow(clippy::result_large_err)]
fn reject_unsupported_system_query_options(
    pairs: &[(String, String)],
) -> Result<(), CanonicalError> {
    // Deduplicated in wire order: a repeated option is one mistake to fix,
    // and the offender list is bounded by the query string, so a linear
    // `contains` is cheaper than a set.
    let mut offending: Vec<&str> = Vec::new();
    for key in pairs.iter().map(|(key, _)| key.as_str()) {
        if key.starts_with('$')
            && !ACCEPTED_SYSTEM_QUERY_OPTIONS.contains(&key)
            && !offending.contains(&key)
        {
            offending.push(key);
        }
    }

    let mut offenders = offending.into_iter();
    let Some(first) = offenders.next() else {
        return Ok(());
    };

    let mut violations = OdataError::invalid_argument().with_field_violation(
        first,
        unsupported_option_detail(first),
        UNSUPPORTED_QUERY_PARAM,
    );
    for option in offenders {
        violations = violations.with_field_violation(
            option,
            unsupported_option_detail(option),
            UNSUPPORTED_QUERY_PARAM,
        );
    }

    Err(violations.create())
}

/// Extract and validate full `OData` query from request parts.
/// - Rejects any `$`-prefixed key outside [`ACCEPTED_SYSTEM_QUERY_OPTIONS`]
/// - Parses $filter, $orderby, $top / limit, $skiptoken / cursor
/// - Enforces budgets and validates formats
/// - Returns unified `ODataQuery`
///
/// # Errors
/// Returns a `CanonicalError` if any `OData` parameter is invalid. Axum
/// renders it as `application/problem+json` via `IntoResponse for
/// CanonicalError`; `canonical_error_middleware` fills `instance` /
/// `trace_id` on the way out.
pub async fn extract_odata_query<S>(
    parts: &mut Parts,
    state: &S,
) -> Result<ODataQuery, CanonicalError>
where
    S: Send + Sync,
{
    // Runs before any value parsing: a request naming an option this
    // extractor does not bind is malformed whatever the other values say.
    // Deserializing the raw pairs first keeps percent-decoding identical to
    // what `Query::<ODataParams>` binds below.
    let Query(pairs) = Query::<Vec<(String, String)>>::from_request_parts(parts, state)
        .await
        .map_err(|e| query_params_invalid_arg(format!("Invalid query parameters: {e}")))?;
    reject_unsupported_system_query_options(&pairs)?;

    let Query(params) = Query::<ODataParams>::from_request_parts(parts, state)
        .await
        .map_err(|e| query_params_invalid_arg(format!("Invalid query parameters: {e}")))?;

    let mut query = ODataQuery::new();

    // Parse filter
    if let Some(raw_filter) = params.filter.as_ref() {
        let raw = raw_filter.trim();
        if !raw.is_empty() {
            if raw.len() > MAX_FILTER_LEN {
                return Err(filter_invalid_arg("Filter too long", "FILTER_TOO_LONG"));
            }

            // Parse filter string using toolkit-odata
            let parsed = toolkit_odata::parse_filter_string(raw).map_err(|e| {
                // Length-only debug log; the canonical's `diagnostic()` carries
                // the actual parser cause for `canonical_error_middleware`.
                tracing::debug!(error = %e, filter_len = raw.len(), "OData filter parsing failed");
                CanonicalError::from(e)
            })?;

            if parsed.node_count() > MAX_NODES {
                tracing::debug!(
                    node_count = parsed.node_count(),
                    max_nodes = MAX_NODES,
                    "Filter complexity budget exceeded"
                );
                return Err(filter_invalid_arg(
                    "Filter too complex",
                    "FILTER_TOO_COMPLEX",
                ));
            }

            // Generate filter hash for cursor consistency (use non-consuming accessor)
            let filter_hash = toolkit_odata::pagination::short_filter_hash(Some(parsed.as_expr()));

            // Extract expression for query
            let core_expr = parsed.into_expr();

            query = query.with_filter(core_expr);
            if let Some(hash) = filter_hash {
                query = query.with_filter_hash(hash);
            }
        }
    }

    // Check for cursor+orderby conflict before parsing either
    if params.cursor.is_some() && params.orderby.is_some() {
        return Err(ODataError::OrderWithCursor.into());
    }

    // Parse cursor first (if present, skip orderby)
    if let Some(cursor_str) = params.cursor.as_ref() {
        let cursor = CursorV1::decode(cursor_str).map_err(|_| ODataError::InvalidCursor)?;
        query = query.with_cursor(cursor);
        // When cursor is present, order is empty (derived from cursor.s later)
        query = query.with_order(ODataOrderBy::empty());
    } else if let Some(raw_orderby) = params.orderby.as_ref() {
        // Parse orderby only when cursor is absent
        let order = parse_orderby(raw_orderby).map_err(CanonicalError::from)?;
        query = query.with_order(order);
    }

    // Parse limit
    if let Some(limit) = params.limit {
        if limit == 0 {
            return Err(ODataError::InvalidLimit.into());
        }
        query = query.with_limit(limit);
    }

    // Parse select
    if let Some(raw_select) = params.select.as_ref() {
        let fields = parse_select(raw_select)?;
        query = query.with_select(fields);
    }

    Ok(query)
}

use std::ops::Deref;

/// Simple Axum extractor for full `OData` query parameters.
/// Parses $filter, $orderby, limit, and cursor parameters.
/// Usage in handlers:
///   async fn `list_users(OData(query)`: `OData`, /* ... */) { /* use `query` */ }
#[derive(Debug, Clone)]
pub struct OData(pub ODataQuery);

impl OData {
    #[inline]
    pub fn into_inner(self) -> ODataQuery {
        self.0
    }
}

impl Deref for OData {
    type Target = ODataQuery;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<ODataQuery> for OData {
    #[inline]
    fn as_ref(&self) -> &ODataQuery {
        &self.0
    }
}

impl From<OData> for ODataQuery {
    #[inline]
    fn from(x: OData) -> Self {
        x.0
    }
}

impl<S> FromRequestParts<S> for OData
where
    S: Send + Sync,
{
    type Rejection = CanonicalError;

    #[allow(clippy::manual_async_fn)]
    fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> impl core::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        async move {
            let query = extract_odata_query(parts, state).await?;
            Ok(OData(query))
        }
    }
}

/// `OData` options together with a gear's own query parameters.
///
/// `query` is validated exactly like [`OData`]. `params` is then decoded from
/// the same query string. `limit` and `$top` reach it under the name that it
/// declares, and so do `cursor` and `$skiptoken`, so a struct with one of the
/// names accepts both. An option that it does not declare is left out, so a
/// struct with `deny_unknown_fields` refuses only keys that are not `OData`'s.
/// Its scalars mean what they mean to [`Query`](axum::extract::Query), and its
/// `Vec` fields collect repeated keys, which `Query` cannot read.
///
/// Requests are refused the way that pair of extractors refuses them: see
/// [`ODataWithRejection`].
#[derive(Debug, Clone)]
pub struct ODataWith<T> {
    /// The validated `OData` options.
    pub query: ODataQuery,
    /// The query string, decoded as `T`.
    pub params: T,
}

impl<T, S> FromRequestParts<S> for ODataWith<T>
where
    T: DeserializeOwned + QueryParams,
    S: Send + Sync,
{
    type Rejection = ODataWithRejection;

    #[allow(clippy::manual_async_fn)]
    fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> impl core::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        async move {
            let query = extract_odata_query(parts, state)
                .await
                .map_err(ODataWithRejection::OData)?;
            let raw = parts.uri.query().unwrap_or_default();
            let folded = match field_names::<T>() {
                Some(declared) => {
                    drop_undeclared_options(&fold_paging_aliases(raw, declared), declared)
                }
                None => fold_paging_aliases(raw, &[]),
            };
            let params = if T::openapi_params().iter().any(|param| param.array) {
                decode_with_lists(&folded)
            } else {
                decode_scalars(&parts.uri, &folded)
            }?;
            Ok(Self { query, params })
        }
    }
}

/// Why [`ODataWith`] refused a request.
///
/// Hand-written lists take [`OData`] and [`Query`](axum::extract::Query) side
/// by side. A generated route that replaces one has to answer a malformed
/// parameter with the same status, headers and body, before and after
/// [`canonical_error_middleware`](crate::api::canonical_error_middleware).
#[derive(Debug)]
pub enum ODataWithRejection {
    /// An `OData` option is malformed: the problem [`OData`] answers with. Also
    /// a problem for any malformed parameter when `T` has a `Vec` field, which
    /// `Query` cannot read.
    OData(CanonicalError),
    /// One of the gear's own parameters is malformed: axum's own answer.
    Params(QueryRejection),
}

impl IntoResponse for ODataWithRejection {
    fn into_response(self) -> Response {
        match self {
            Self::OData(problem) => problem.into_response(),
            Self::Params(refused) => refused.into_response(),
        }
    }
}

fn undecodable(reason: impl std::fmt::Display) -> ODataWithRejection {
    ODataWithRejection::OData(query_params_invalid_arg(format!(
        "Invalid query parameters: {reason}"
    )))
}

/// Decode a struct without lists as a hand-written route does, with axum's
/// `Query`. The shared codec is more lenient: it reads `on` as `true` and an
/// empty number as absent.
#[allow(clippy::result_large_err)]
fn decode_scalars<T: DeserializeOwned>(sent: &Uri, folded: &str) -> Result<T, ODataWithRejection> {
    // The folded query, not the sent one: a struct that refuses unknown keys
    // would blame a valid `$top`. `limit` is a byte longer than `$top`; without
    // the leading slash the longest URI still fits.
    let Ok(folded) = PathAndQuery::try_from(format!("?{folded}")) else {
        // `$skiptoken` is longer than `cursor` by more than that byte. The other
        // decoder needs no URI and reads scalars alike. Its refusal is axum's
        // when the sent query is refused too, as below.
        return decode_with_lists(folded).map_err(|refused| match Query::<T>::try_from_uri(sent) {
            Err(refused) => ODataWithRejection::Params(refused),
            Ok(_) => refused,
        });
    };
    match Query::<T>::try_from_uri(&folded.into()) {
        Ok(Query(params)) => Ok(params),
        Err(refused) if Query::<T>::try_from_uri(sent).is_err() => {
            Err(ODataWithRejection::Params(refused))
        }
        // A hand-written route ignores the alias this is about.
        Err(refused) => Err(undecodable(refused.body_text())),
    }
}

/// Decode a struct with lists, which `Query` cannot read, with the shared
/// codec. The scalars beside the lists are still read as strictly as `Query`
/// reads them.
#[allow(clippy::result_large_err)]
fn decode_with_lists<T: DeserializeOwned>(folded: &str) -> Result<T, ODataWithRejection> {
    let pairs: Vec<(String, String)> = from_query_string(folded).map_err(undecodable)?;
    // First, because the codec's own refusal offers `on` as a boolean. One value
    // per key is enough: the codec refuses a repeated scalar.
    let mut seen = std::collections::HashSet::new();
    let mut scalars: Vec<(&str, &str)> = pairs
        .iter()
        .filter(|(key, _)| seen.insert(key))
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let list = Cell::new(None);
    loop {
        let values = scalars.iter().map(|&(key, value)| {
            let list = &list;
            (key, StrictScalar { key, value, list })
        });
        let Err(refused) = T::deserialize(MapDeserializer::<_, ValueError>::new(values)) else {
            return from_query_string(folded).map_err(undecodable);
        };
        // A list may refuse to be empty. Without its key serde uses the default,
        // which `QueryParams` requires.
        let Some(list) = list.take() else {
            return Err(undecodable(refused));
        };
        scalars.retain(|(key, _)| *key != list);
    }
}

/// A query value that parses the way `Query` parses it. A list is left to the
/// shared codec: it reads as empty, and its key is noted in `list`.
struct StrictScalar<'a, 'l> {
    key: &'a str,
    value: &'a str,
    list: &'l Cell<Option<&'a str>>,
}

impl<'de> IntoDeserializer<'de, ValueError> for StrictScalar<'de, '_> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

macro_rules! parse_strictly {
    ($($method:ident => $visit:ident,)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueError> {
            visitor.$visit(self.value.parse().map_err(serde::de::Error::custom)?)
        }
    )*};
}

impl<'de> Deserializer<'de> for StrictScalar<'de, '_> {
    type Error = ValueError;

    parse_strictly! {
        deserialize_bool => visit_bool,
        deserialize_i8 => visit_i8,
        deserialize_i16 => visit_i16,
        deserialize_i32 => visit_i32,
        deserialize_i64 => visit_i64,
        deserialize_i128 => visit_i128,
        deserialize_u8 => visit_u8,
        deserialize_u16 => visit_u16,
        deserialize_u32 => visit_u32,
        deserialize_u64 => visit_u64,
        deserialize_u128 => visit_u128,
        deserialize_f32 => visit_f32,
        deserialize_f64 => visit_f64,
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueError> {
        visitor.visit_borrowed_str(self.value)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueError> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, ValueError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueError> {
        self.list.set(Some(self.key));
        visitor.visit_seq(SeqDeserializer::new(std::iter::empty::<Self>()))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, ValueError> {
        visitor.visit_enum(self.value.into_deserializer())
    }

    serde::forward_to_deserialize_any! {
        char str string bytes byte_buf unit unit_struct tuple tuple_struct map
        struct identifier ignored_any
    }
}

/// The names under which serde reads the fields of `T`, aliases included.
/// `QueryParams` does not see every rename. `None` if serde does not say, as for
/// a struct with a flattened field.
fn field_names<T: DeserializeOwned>() -> Option<&'static [&'static str]> {
    struct Names<'a>(&'a mut Option<&'static [&'static str]>);

    impl<'de> Deserializer<'de> for Names<'_> {
        type Error = ValueError;

        fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, ValueError> {
            Err(serde::de::Error::custom("only the names are read"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, ValueError> {
            *self.0 = Some(fields);
            self.deserialize_any(visitor)
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    let mut names = None;
    // Always an error: `T` is not built.
    drop(T::deserialize(Names(&mut names)));
    names
}

/// `raw` with each paging option spelled as `declared` has it: `limit` or
/// `$top`, `cursor` or `$skiptoken`. Every other byte stays as it was sent.
fn fold_paging_aliases(raw: &str, declared: &[&str]) -> String {
    let spelling = |name, alias| {
        if !declared.contains(&name) && declared.contains(&alias) {
            alias
        } else {
            name
        }
    };
    let limit = spelling("limit", "$top");
    let cursor = spelling("cursor", "$skiptoken");
    let fold = |pair: &str| {
        let (key, decoded) = pair_key(pair);
        let folded = match decoded.as_str() {
            "limit" | "$top" => limit,
            "cursor" | "$skiptoken" => cursor,
            _ => key,
        };
        format!("{folded}{}", &pair[key.len()..])
    };
    raw.split('&').map(fold).collect::<Vec<_>>().join("&")
}

/// `folded` without the `OData` options that are not in `declared`: they are
/// already validated, and a struct that refuses unknown keys would refuse them.
/// Every other pair stays as it was sent.
fn drop_undeclared_options(folded: &str, declared: &[&str]) -> String {
    let keep = |pair: &&str| {
        let (_, key) = pair_key(pair);
        let key = key.as_str();
        let option =
            matches!(key, "limit" | "cursor") || ACCEPTED_SYSTEM_QUERY_OPTIONS.contains(&key);
        !option || declared.contains(&key)
    };
    folded.split('&').filter(keep).collect::<Vec<_>>().join("&")
}

/// The key of a query pair as it was sent, and percent-decoded.
fn pair_key(pair: &str) -> (&str, String) {
    let key = pair.split_once('=').map_or(pair, |(key, _)| key);
    let decoded: Vec<(String, String)> = from_query_string(key).unwrap_or_default();
    let decoded = decoded.into_iter().next().map(|(key, _)| key);
    (key, decoded.unwrap_or_default())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "odata_tests.rs"]
mod odata_tests;

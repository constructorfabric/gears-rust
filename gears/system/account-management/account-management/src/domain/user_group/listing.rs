//! What the lists of user groups and of their members have in common: the size
//! of a page, the refusal of `$select`, and the binding of a cursor to the list
//! it was issued for.

use toolkit_macros::domain_model;
use toolkit_odata::ODataQuery;
use toolkit_security::{AccessScope, ScopeFilter, ScopeValue, SecurityContext};
use uuid::Uuid;

use crate::domain::error::DomainError;

/// The largest page a caller may ask for.
pub const MAX_PAGE_SIZE: u64 = 100;

/// The page size when the caller does not ask for one.
const DEFAULT_PAGE_SIZE: u64 = 50;

/// The largest page that a deployment gives out. At most [`MAX_PAGE_SIZE`].
#[domain_model]
#[derive(Debug, Clone, Copy)]
pub struct PageLimit(u64);

impl PageLimit {
    /// `listing_max_top` is the limit of the deployment for all lists.
    #[must_use]
    pub fn new(listing_max_top: u32) -> Self {
        Self(u64::from(listing_max_top).min(MAX_PAGE_SIZE))
    }

    /// The size of the page for a caller who asked for `requested` rows.
    ///
    /// # Errors
    ///
    /// [`DomainError::Validation`] when `requested` is not 1 to
    /// [`MAX_PAGE_SIZE`].
    pub fn size(self, requested: Option<u64>) -> Result<u64, DomainError> {
        let limit = requested.unwrap_or(DEFAULT_PAGE_SIZE);
        if !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(DomainError::Validation {
                detail: format!("limit must be 1 to {MAX_PAGE_SIZE}, got {limit}"),
            });
        }
        Ok(limit.min(self.0))
    }
}

/// Refuse a selection of fields. The answers always have all fields, so it would
/// be ignored. `list` names the operation in the error.
///
/// # Errors
///
/// [`DomainError::Validation`] when `query` selects fields.
pub fn refuse_select(query: &ODataQuery, list: &str) -> Result<(), DomainError> {
    if query.has_select() {
        return Err(DomainError::Validation {
            detail: format!("{list} does not support $select"),
        });
    }
    Ok(())
}

/// Accept only a cursor of this list, and let the cursors of the next page
/// belong to it too. `list` names the operation in the error, and `filter` is
/// the text of what the caller filters by.
///
/// A cursor without a fingerprint is refused as well. The pagination helper
/// would accept it, but no cursor of these lists is issued without one.
///
/// The keys in the cursor are not covered by the fingerprint, and a client can write
/// its own. That only moves the page, but no key may have U+0000: `PostgreSQL` refuses
/// a text with it, and that would be an error of the server.
///
/// # Errors
///
/// [`DomainError::Validation`]
/// * with `FILTER_MISMATCH` for a cursor of another list: another filter, tenant,
///   caller or visibility of the caller;
/// * with `INVALID_CURSOR` for a key with U+0000.
pub fn bind_cursor(
    mut query: ODataQuery,
    list: &str,
    ctx: &SecurityContext,
    scope: &AccessScope,
    tenant_id: Uuid,
    filter: &str,
) -> Result<ODataQuery, DomainError> {
    let fingerprint = list_fingerprint(ctx, scope, tenant_id, filter);
    if let Some(cursor) = &query.cursor {
        let refused = |why: &str| DomainError::Validation {
            detail: format!("{list} query rejected: {why}"),
        };
        if cursor.f.as_ref() != Some(&fingerprint) {
            return Err(refused(
                "FILTER_MISMATCH (the cursor was issued for another filter, tenant or caller)",
            ));
        }
        if cursor.k.iter().any(|key| key.contains('\0')) {
            return Err(refused("INVALID_CURSOR (a key in the cursor has U+0000)"));
        }
    }
    query.filter_hash = Some(fingerprint);
    Ok(query)
}

/// What a cursor depends on: the caller, what the caller may see, the tenant
/// and the filter. It is a hash, because the client can read its cursor and
/// must not learn the scope from it.
fn list_fingerprint(
    ctx: &SecurityContext,
    scope: &AccessScope,
    tenant_id: Uuid,
    filter: &str,
) -> String {
    let source = format!(
        "{}|{tenant_id}|{filter}|{}",
        ctx.subject_id(),
        visibility(scope)
    );
    Uuid::new_v5(&Uuid::NAMESPACE_OID, source.as_bytes())
        .simple()
        .to_string()
}

/// The scope as text. The same constraints give the same text, whatever the
/// order in which the policy returned them.
fn visibility(scope: &AccessScope) -> String {
    let filter_text = |filter: &ScopeFilter| match filter {
        ScopeFilter::In(set) => {
            let values = sorted(set.values().iter().map(ScopeValue::to_string));
            format!("{} in {values:?}", set.property())
        }
        other => format!("{other:?}"),
    };
    let constraints = scope
        .constraints()
        .iter()
        .map(|constraint| format!("{:?}", sorted(constraint.filters().iter().map(filter_text))));
    format!("{} {:?}", scope.is_unconstrained(), sorted(constraints))
}

fn sorted(texts: impl Iterator<Item = String>) -> Vec<String> {
    let mut texts: Vec<_> = texts.collect();
    texts.sort_unstable();
    texts
}

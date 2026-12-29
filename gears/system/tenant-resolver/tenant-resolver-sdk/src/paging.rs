//! `get_descendants` visits tenants in pre-order, sorting siblings by UUID bytes. Each
//! [`DescendantsCursor`] encodes a version, the last emitted path and a digest of `id`,
//! `status`, `barrier_mode` and `max_depth`. The next page reapplies these filters and
//! resumes after that path even if the tenant disappeared.
//!
//! On a stable tree, pages form one traversal. Parents precede children, possibly on
//! earlier pages. A status filter can hide a parent without changing its children's
//! `parent_id`.
//!
//! To rebuild paths, keep an id stack across pages, starting with the root of the query.
//! Pop until the top matches `parent_id`, then push the child. An empty stack means the
//! path is unknown. Never guess a parent or read the opaque cursor.
//!
//! Pages do not share a snapshot. Tenants that stay eligible at the same path appear
//! exactly once. Changes to membership, status or barriers can cause omissions or leave
//! parents missing or out of order. Moving an emitted tenant past the cursor can repeat
//! it.
//!
//! Use [`paginate`] for a loaded subtree. Native paging with [`resume_path`] and
//! [`cursor_after`] must preserve order, prune branches and issue cursors only on full
//! pages.

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::crypto::hash::Sha256;

use crate::error::{INVALID_LIMIT, invalid_argument, invalid_cursor};
use crate::models::{
    BarrierMode, GetDescendantsOptions, GetDescendantsPage, TenantId, TenantRef, matches_status,
};

/// Page size of `get_descendants` when the caller sets none.
pub const DEFAULT_DESCENDANTS_LIMIT: u32 = 500;

/// The largest page size of `get_descendants`.
pub const MAX_DESCENDANTS_LIMIT: u32 = 5000;

/// Maximum cursor depth below the starting tenant. Deeper paths fail with `Internal` only
/// when a continuation is needed.
pub const MAX_CURSOR_DEPTH: usize = 256;

/// The longest cursor accepted, in bytes: a cursor of [`MAX_CURSOR_DEPTH`] ids.
pub const MAX_CURSOR_BYTES: usize = base64_len(HEADER_LEN + MAX_CURSOR_DEPTH * ID_LEN);

const VERSION: u8 = 1;
const BINDING_LEN: usize = 16;
const HEADER_LEN: usize = 1 + BINDING_LEN;
const ID_LEN: usize = 16;

/// Length of the unpadded base64 encoding of `n` bytes.
const fn base64_len(n: usize) -> usize {
    (n * 4).div_ceil(3)
}

/// Opaque position in a `get_descendants` walk, valid only for the query that
/// produced it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(transparent)]
#[schema(value_type = String)]
pub struct DescendantsCursor(String);

impl DescendantsCursor {
    /// Wraps a cursor received from the resolver.
    #[must_use]
    pub fn from_token(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    /// The cursor as sent on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl toolkit_contract::query::QueryScalar for DescendantsCursor {}

/// Checks the page size and the cursor of `options` for the query on `id`,
/// before any tenant is read.
///
/// # Errors
///
/// `InvalidArgument` with reason [`INVALID_LIMIT`] for a `limit` of `0` or above
/// [`MAX_DESCENDANTS_LIMIT`], [`INVALID_CURSOR`](crate::error::INVALID_CURSOR)
/// for a cursor of another query, one that does not decode or one above
/// [`MAX_CURSOR_BYTES`].
pub fn validate_descendants_options(
    id: TenantId,
    options: &GetDescendantsOptions,
) -> Result<(), CanonicalError> {
    page_size(options)?;
    if let Some(cursor) = options.cursor() {
        decode(cursor, &binding(id, options))?;
    }
    Ok(())
}

/// Page a complete subtree in any input order. Follow `parent_id` links, ignoring
/// duplicates and unreachable tenants. Resume after the cursor in pre-order with siblings
/// sorted by id. Prune below `max_depth` and skip self-managed subtrees under
/// [`BarrierMode::Respect`]. Apply `status` only to emitted rows.
///
/// # Errors
///
/// - `InvalidArgument` for a bad `limit` or cursor (see
///   [`validate_descendants_options`]).
/// - `Internal` if a continuation requires a path deeper than [`MAX_CURSOR_DEPTH`].
pub fn paginate(
    tenant: TenantRef,
    subtree: impl IntoIterator<Item = TenantRef>,
    options: &GetDescendantsOptions,
) -> Result<GetDescendantsPage, CanonicalError> {
    let limit = page_size(options)?;
    let binding = binding(tenant.id, options);
    let resume = options
        .cursor()
        .map(|cursor| decode(cursor, &binding))
        .transpose()?;

    let children = children_by_parent(tenant.id, subtree);
    let respect = options.barrier_mode() == BarrierMode::Respect;
    let max_depth = options.max_depth();

    let mut descendants: Vec<TenantRef> = Vec::new();
    let mut last_path: Vec<TenantId> = Vec::new();
    let mut next_cursor = None;
    let mut path: Vec<TenantId> = Vec::new();
    let mut stack: Vec<(&TenantRef, usize)> = Vec::new();
    push_children(&mut stack, &children, tenant.id, 1);

    while let Some((node, depth)) = stack.pop() {
        if (respect && node.self_managed) || max_depth.is_some_and(|max| depth > max as usize) {
            continue;
        }
        path.truncate(depth - 1);
        path.push(node.id);

        let after_cursor = resume
            .as_deref()
            .is_none_or(|resume| path.as_slice() > resume);
        if !after_cursor && !resume.as_deref().is_some_and(|r| r.starts_with(&path)) {
            // This tenant and its whole subtree precede the cursor.
            continue;
        }
        if after_cursor && matches_status(node, options.status()) {
            if descendants.len() == limit {
                next_cursor = Some(encode(&binding, &last_path)?);
                break;
            }
            descendants.push(node.clone());
            last_path.clone_from(&path);
        }
        push_children(&mut stack, &children, node.id, depth + 1);
    }

    Ok(GetDescendantsPage::new(
        tenant,
        descendants,
        next_cursor,
        options.limit(),
    ))
}

/// For native paging, return the previous page's last path below `id`, or `None` for the
/// first page. Resume at the first eligible path strictly after it, even if the old path
/// disappeared.
///
/// Compare UUIDs lexicographically by bytes, with prefixes first. For example, `[50]`,
/// `[50, 10]`, `[50, 70]`, `[60]`.
///
/// # Errors
///
/// `InvalidArgument` with reason [`INVALID_CURSOR`](crate::error::INVALID_CURSOR)
/// for a cursor of another query, one that does not decode or one above
/// [`MAX_CURSOR_BYTES`].
pub fn resume_path(
    id: TenantId,
    options: &GetDescendantsOptions,
) -> Result<Option<Vec<TenantId>>, CanonicalError> {
    options
        .cursor()
        .map(|cursor| decode(cursor, &binding(id, options)))
        .transpose()
}

/// For native paging, encode the last tenant's path excluding the starting `id`. Issue a
/// cursor only for a full page with another eligible tenant.
///
/// # Errors
///
/// `Internal` for an empty path or one deeper than [`MAX_CURSOR_DEPTH`].
pub fn cursor_after(
    id: TenantId,
    options: &GetDescendantsOptions,
    path: &[TenantId],
) -> Result<DescendantsCursor, CanonicalError> {
    if path.is_empty() {
        tracing::error!("get_descendants: a next cursor needs the path of the page's last tenant");
        return Err(CanonicalError::internal("the descendants page cannot be continued").create());
    }
    encode(&binding(id, options), path)
}

/// Track only the previous cursor path. Each cursor must match the query, end at the
/// page's last tenant and advance in [`paginate`] order. Compare paths, since `[50, 10]`
/// follows `[50]` despite its smaller final id.
pub(crate) struct WalkProgress {
    binding: [u8; BINDING_LEN],
    last_path: Vec<TenantId>,
}

impl WalkProgress {
    /// The start of the walk of `id` under the query of `options`.
    pub(crate) fn new(id: TenantId, options: &GetDescendantsOptions) -> Self {
        Self {
            binding: binding(id, options),
            last_path: Vec::new(),
        }
    }

    /// Moves to `cursor`, the next cursor of a page that ends with `last`.
    ///
    /// # Errors
    ///
    /// What is wrong with the cursor. The resolver issued it, so this is never
    /// the caller's `InvalidArgument`.
    pub(crate) fn advance(
        &mut self,
        cursor: &DescendantsCursor,
        last: TenantId,
    ) -> Result<(), &'static str> {
        let path = decode(cursor, &self.binding)
            .map_err(|_| "a next cursor is not a cursor of this query")?;
        if path.last() != Some(&last) {
            return Err("a next cursor does not end at the last descendant of its page");
        }
        if path <= self.last_path {
            return Err("a next cursor does not move the walk forward");
        }
        self.last_path = path;
        Ok(())
    }
}

/// The page size of `options` as a count.
fn page_size(options: &GetDescendantsOptions) -> Result<usize, CanonicalError> {
    let limit = options.limit();
    if limit == 0 || limit > MAX_DESCENDANTS_LIMIT {
        return Err(invalid_argument(
            "limit",
            format!("limit must be between 1 and {MAX_DESCENDANTS_LIMIT}"),
            INVALID_LIMIT,
        ));
    }
    Ok(limit as usize)
}

/// Children of each tenant reachable below `start`, ordered by id.
fn children_by_parent(
    start: TenantId,
    subtree: impl IntoIterator<Item = TenantRef>,
) -> HashMap<TenantId, Vec<TenantRef>> {
    let mut seen = std::collections::HashSet::new();
    let mut children: HashMap<TenantId, Vec<TenantRef>> = HashMap::new();
    for node in subtree {
        if node.id == start || !seen.insert(node.id) {
            continue;
        }
        if let Some(parent) = node.parent_id {
            children.entry(parent).or_default().push(node);
        }
    }
    for siblings in children.values_mut() {
        siblings.sort_by_key(|node| node.id);
    }
    children
}

/// Pushes the children of `parent` so that the smallest id is popped first.
fn push_children<'a>(
    stack: &mut Vec<(&'a TenantRef, usize)>,
    children: &'a HashMap<TenantId, Vec<TenantRef>>,
    parent: TenantId,
    depth: usize,
) {
    if let Some(siblings) = children.get(&parent) {
        stack.extend(siblings.iter().rev().map(|node| (node, depth)));
    }
}

/// Digest of the query a cursor belongs to. The status filter is a set: its
/// order and repetitions do not change the query.
fn binding(id: TenantId, options: &GetDescendantsOptions) -> [u8; BINDING_LEN] {
    let mut statuses: Vec<i16> = options
        .status()
        .iter()
        .map(|status| status.as_smallint())
        .collect();
    statuses.sort_unstable();
    statuses.dedup();

    let mut hash = Sha256::new();
    hash.update(b"tenant-resolver/descendants/v1");
    hash.update(id.0.as_bytes());
    hash.update([match options.barrier_mode() {
        BarrierMode::Ignore => 1u8,
        _ => 0u8,
    }]);
    match options.max_depth() {
        Some(depth) => {
            hash.update([1u8]);
            hash.update(depth.to_be_bytes());
        }
        None => hash.update([0u8]),
    }
    for status in statuses {
        hash.update(status.to_be_bytes());
    }
    let digest = hash.finalize();
    let mut binding = [0u8; BINDING_LEN];
    binding.copy_from_slice(&digest[..BINDING_LEN]);
    binding
}

fn encode(
    binding: &[u8; BINDING_LEN],
    path: &[TenantId],
) -> Result<DescendantsCursor, CanonicalError> {
    if path.len() > MAX_CURSOR_DEPTH {
        tracing::error!(
            depth = path.len(),
            max_depth = MAX_CURSOR_DEPTH,
            "get_descendants: the page ends deeper than MAX_CURSOR_DEPTH, no cursor can encode it"
        );
        return Err(CanonicalError::internal("the descendants page cannot be continued").create());
    }
    let mut bytes = Vec::with_capacity(HEADER_LEN + path.len() * ID_LEN);
    bytes.push(VERSION);
    bytes.extend_from_slice(binding);
    for id in path {
        bytes.extend_from_slice(id.0.as_bytes());
    }
    Ok(DescendantsCursor(URL_SAFE_NO_PAD.encode(bytes)))
}

fn decode(
    cursor: &DescendantsCursor,
    binding: &[u8; BINDING_LEN],
) -> Result<Vec<TenantId>, CanonicalError> {
    if cursor.0.len() > MAX_CURSOR_BYTES {
        return Err(invalid_cursor());
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(cursor.0.as_bytes())
        .map_err(|_| invalid_cursor())?;
    let Some((header, ids)) = bytes.split_at_checked(HEADER_LEN) else {
        return Err(invalid_cursor());
    };
    if header[0] != VERSION
        || header[1..] != binding[..]
        || ids.is_empty()
        || !ids.len().is_multiple_of(ID_LEN)
        || ids.len() > MAX_CURSOR_DEPTH * ID_LEN
    {
        return Err(invalid_cursor());
    }
    Ok(ids
        .as_chunks::<ID_LEN>()
        .0
        .iter()
        .map(|chunk| TenantId(uuid::Uuid::from_bytes(*chunk)))
        .collect())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "paging_tests.rs"]
mod paging_tests;

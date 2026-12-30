// Created: 2026-09-11 by Constructor Tech
// Updated: 2026-12-30 by Constructor Tech
//! `Service::list` and `Service::list_secrets`, the collection read
//! (`GET /credstore/v1/credentials`, ADR-0005/ADR-0004): metadata through
//! `list`, secrets through `list_secrets`, one shared pipeline.
//!
//! Child module of [`crate::domain::secret::service`] (see that module's
//! `mod list;` doc comment for why): this file's `impl Service` block
//! reaches `Service`'s private fields and helpers (`repo`, `dir`, `plugins`,
//! `metrics`, `scope_for_timed`, `resolve_stored`, `read_value_for_row`)
//! without exposing any of them beyond the `service` module subtree.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use credstore_sdk::field;
use credstore_sdk::{
    CredStorePluginClientV2, Credential, OwnerId, SecretListItem, SecretRef, SecretValue, TenantId,
};
use futures::stream::{self, StreamExt};
use toolkit_odata::{CursorV1, ODataOrderBy, ODataQuery, OrderKey, Page, PageInfo, SortDir};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::authz::{self, RowClamp, actions};
use crate::domain::error::DomainError;
use crate::domain::ports::audit::{AuditOperation, AuditOutcome};
use crate::domain::ports::metrics::ReadOutcome;
use crate::domain::secret::list_filter::{self, ListDirection, ParsedFilter};
use crate::domain::secret::model::SecretRow;
use crate::domain::secret::reduce::{self, Reduced};
use crate::domain::secret::type_resolver::ResolvedSecretType;

use super::{Service, ValueRead};

/// Default page size when the caller sends no `limit`/`$top` (ADR-0005
/// follows the platform's generic pagination default; credstore names no
/// smaller default of its own).
const DEFAULT_LIMIT: u64 = 50;

/// Bounded parallelism for a page's secret value reads (ADR-0004): a handful
/// of in-flight reads amortises a remote vault's RTT without stampeding it,
/// and the page size (`limit`) bounds the total there is ever to read.
const SECRET_READ_CONCURRENCY: usize = 8;

/// Map a [`toolkit_odata::Error`] (cursor/order/filter-consistency failures
/// the toolkit itself detects) onto the domain error shape the rest of this
/// module's validation already uses, so every rejection — toolkit-detected
/// or credstore-specific — renders through the same `CredentialResource`
/// mapping at the REST boundary.
fn map_odata_err(err: &toolkit_odata::Error) -> DomainError {
    use toolkit_odata::Error;
    let (field, reason): (&'static str, &'static str) = match err {
        Error::OrderMismatch => ("$orderby", field::ORDER_MISMATCH),
        Error::FilterMismatch => ("$filter", field::FILTER_MISMATCH),
        Error::InvalidCursor
        | Error::CursorInvalidBase64
        | Error::CursorInvalidJson
        | Error::CursorInvalidVersion
        | Error::CursorInvalidKeys
        | Error::CursorInvalidFields
        | Error::CursorInvalidDirection => ("cursor", field::INVALID_CURSOR),
        Error::InvalidOrderByField(_) => ("$orderby", field::INVALID_ORDERBY_FIELD),
        Error::InvalidFilter(_) => ("$filter", field::INVALID_FILTER),
        Error::InvalidLimit => ("limit", field::INVALID_LIMIT),
        Error::OrderWithCursor => ("$orderby", field::ORDER_WITH_CURSOR),
        Error::Db(_) | Error::ParsingUnavailable(_) => {
            return DomainError::internal(format!("OData: {err}"));
        }
    };
    DomainError::InvalidRequest {
        field,
        reason,
        detail: err.to_string(),
    }
}

fn invalid_cursor(detail: impl Into<String>) -> DomainError {
    DomainError::InvalidRequest {
        field: "cursor",
        reason: field::INVALID_CURSOR,
        detail: detail.into(),
    }
}

/// Build the `Credential` a reduced reference resolves to — the same
/// construction [`Service::resolve_credential`] applies for the point read,
/// so a list item and a point read of the same reference always agree.
fn build_credential(key: &SecretRef, secret_type: String, reduced: &Reduced<'_>) -> Credential {
    Credential {
        reference: key.clone(),
        secret_type,
        sharing: reduced.effective.sharing,
        inheritance: reduced.inheritance,
        expires_at: reduced.effective.expires_at,
        own: reduced.own_row(),
    }
}

/// Which half of the collection read a call serves: the metadata items
/// (`Service::list`, action `list`) or the secret items
/// (`Service::list_secrets`, action `read_secret` alone). The secret half
/// never builds a [`Credential`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListMode {
    Metadata,
    Secrets,
}

/// The items of one page, of the kind the [`ListMode`] asked for.
enum ListedItems {
    Credentials(Vec<Credential>),
    Secrets(Vec<SecretListItem>),
}

/// One winner whose backend value phase 2 of a secret read still has to read
/// (`Service::reduce_and_authorize`): the reference key, the id and expiry of
/// the effective record, a clone of the winning row, and its resolved GTS id,
/// every argument [`Service::read_value_for_row`] needs plus what the item carries,
/// captured up front (owned, not borrowed, so the phase-2 fan-out closure
/// needs no lifetime the compiler must check against every call site) so the
/// fan-out shares nothing mutable beyond `&self`.
struct SecretReadJob {
    key: SecretRef,
    effective_id: Uuid,
    expires_at: Option<time::OffsetDateTime>,
    winner: SecretRow,
    gts_id: String,
}

impl SecretReadJob {
    /// The finished item. `read_row` is the row the value read ended on, newer
    /// than `winner` after a re-read; when it is the effective record, the
    /// item takes its expiry from it.
    fn into_item(self, read_row: &SecretRow, secret: Option<SecretValue>) -> SecretListItem {
        SecretListItem {
            reference: self.key,
            secret_type: self.gts_id,
            expires_at: if read_row.id == self.effective_id {
                read_row.expires_at
            } else {
                self.expires_at
            },
            secret,
        }
    }
}

/// One result slot of a secret read, in reference order: an item already
/// complete (an expired record: no secret) or the index of a value read still
/// to land.
enum Slot {
    Ready(SecretListItem),
    Read(usize),
}

impl Service {
    /// The metadata collection read (ADR-0005): one reduced [`Credential`]
    /// per reference, rooted at the caller's tenant and walking upward
    /// through its ancestor chain only. Requires `list`. The secrets of the
    /// collection are read by [`Self::list_secrets`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidRequest`] for every validation failure
    /// this endpoint defines (see [`crate::domain::secret::list_filter`]):
    /// an unsupported `$filter`/`$orderby`/`$select` field or shape
    /// (including `secret` in `$select`, `INVALID_SELECT`), an out-of-range
    /// `limit`, or a malformed or inconsistent cursor.
    pub async fn list(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<Credential>, DomainError> {
        let (items, page_info) = self.list_page(ctx, query, ListMode::Metadata).await?;
        match items {
            ListedItems::Credentials(items) => Ok(Page { items, page_info }),
            ListedItems::Secrets(_) => Err(DomainError::internal(
                "the metadata collection read produced secret items",
            )),
        }
    }

    /// The secret collection read (ADR-0005/ADR-0004): one [`SecretListItem`]
    /// per reference, same walk, order and pagination as [`Self::list`] and a
    /// `$filter` limited to `reference`, `type` and `expires_at`, each
    /// carrying the reference, type, expiry and value and nothing
    /// administrative. Requires `read_secret` alone; no
    /// [`Credential`] is built. `$select` is optional and may name only
    /// `reference`, `type`, `expires_at` and `secret`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidRequest`] for every validation failure
    /// this endpoint defines: an unsupported `$filter`/`$orderby`/`$select`
    /// field or shape (a `$select` field other than `reference`, `type`,
    /// `expires_at` and `secret` is `SECRET_SELECT_FIELDS`), an out-of-range
    /// `limit`, or a malformed or inconsistent cursor.
    pub async fn list_secrets(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<SecretListItem>, DomainError> {
        let (items, page_info) = self.list_page(ctx, query, ListMode::Secrets).await?;
        match items {
            ListedItems::Secrets(items) => Ok(Page { items, page_info }),
            ListedItems::Credentials(_) => Err(DomainError::internal(
                "the secret collection read produced metadata items",
            )),
        }
    }

    /// The shared pipeline of both collection reads: validation, PDP,
    /// candidate query, reduction, pagination and cursor.
    async fn list_page(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
        mode: ListMode,
    ) -> Result<(ListedItems, PageInfo), DomainError> {
        if let Some(fields) = query.selected_fields() {
            list_filter::validate_select(fields)?;
            match mode {
                ListMode::Metadata => list_filter::validate_metadata_select(fields)?,
                ListMode::Secrets => list_filter::validate_secret_select(fields)?,
            }
        }
        let parsed_filter = &match query.filter() {
            Some(expr) => list_filter::parse_filter(expr)?,
            None => ParsedFilter::default(),
        };
        let with_secrets = mode == ListMode::Secrets;
        if with_secrets {
            list_filter::validate_secret_filter(parsed_filter)?;
        }

        let limit = match query.limit {
            Some(l) if l > self.list.max_limit => {
                return Err(DomainError::InvalidRequest {
                    field: "limit",
                    reason: field::INVALID_LIMIT,
                    detail: format!("limit must be <= {}", self.list.max_limit),
                });
            }
            Some(l) => l,
            None => DEFAULT_LIMIT.min(self.list.max_limit),
        };

        let (direction, cursor_reference) = if let Some(cursor) = &query.cursor {
            let effective_order =
                ODataOrderBy::from_signed_tokens(&cursor.s).map_err(|e| map_odata_err(&e))?;
            let [key] = effective_order.0.as_slice() else {
                return Err(invalid_cursor("cursor does not name a single sort key"));
            };
            if !key.field.eq_ignore_ascii_case("reference") {
                return Err(invalid_cursor("cursor was not minted by this endpoint"));
            }
            toolkit_odata::validate_cursor_against(
                cursor,
                &effective_order,
                query.filter_hash.as_deref(),
            )
            .map_err(|e| map_odata_err(&e))?;
            let [only_key] = cursor.k.as_slice() else {
                return Err(invalid_cursor("cursor does not carry exactly one key"));
            };
            let direction = match cursor.o {
                SortDir::Asc => ListDirection::Asc,
                SortDir::Desc => ListDirection::Desc,
            };
            (direction, Some(only_key.clone()))
        } else {
            (list_filter::validate_orderby(&query.order)?, None)
        };

        let req = TenantId(ctx.subject_tenant_id());
        let subject = OwnerId(ctx.subject_id());
        let chain = self.dir.ancestor_chain(ctx, req).await?.ids;

        // The secret read requires `read_secret` alone (it admits no
        // record-only field, validated above); the metadata read requires
        // `list`.
        let required_action = if with_secrets {
            actions::READ_SECRET
        } else {
            actions::LIST
        };

        // Before step 1: one PDP evaluation per required action on the base
        // credential type; the resulting type constraint becomes step 1's SQL
        // clamp (ADR-0005, ADR-0010) — never a scan of every visible row
        // followed by an in-memory authorization pass, and never one
        // evaluation per type.
        let allowed = self
            .permitted_rows(
                ctx,
                req,
                parsed_filter.type_uuid_in.as_deref(),
                required_action,
            )
            .await?;
        // A denial, or a decision that admits nothing, never reaches here
        // (`permitted_rows` returned 403). A `$filter type` that shares no type
        // with the grant stays in the clamp, and step 1 finds no row. This
        // branch only keeps an empty clamp, should one ever appear, from
        // reaching the query.
        if allowed.is_empty() {
            return Ok((
                if with_secrets {
                    ListedItems::Secrets(Vec::new())
                } else {
                    ListedItems::Credentials(Vec::new())
                },
                PageInfo {
                    next_cursor: None,
                    prev_cursor: None,
                    limit,
                },
            ));
        }
        let type_scope = allowed.to_scope();

        let fetch_limit = limit
            .checked_add(1)
            .ok_or_else(|| DomainError::internal("limit + 1 overflowed u64"))?;
        // The type clamp here is the PDP-permitted set computed above (the
        // caller's own `$filter type in (…)` is already folded into it) —
        // `has_more`/cursor minting below therefore count only references
        // the caller may see.
        let mut refs = self
            .repo
            .list_candidate_references(
                req,
                subject,
                &chain,
                parsed_filter.reference_in.as_deref(),
                &type_scope,
                cursor_reference.as_deref(),
                direction.is_desc(),
                fetch_limit,
            )
            .await?;

        let has_more = refs.len() as u64 > limit;
        if has_more {
            refs.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }

        let items = self
            .reduce_and_authorize(
                ctx,
                req,
                subject,
                &chain,
                &refs,
                parsed_filter,
                &allowed,
                with_secrets,
            )
            .await?;

        let next_cursor = if has_more {
            let last_reference = refs
                .last()
                .cloned()
                .ok_or_else(|| DomainError::internal("has_more true but no references fetched"))?;
            let order_dir = if direction.is_desc() {
                SortDir::Desc
            } else {
                SortDir::Asc
            };
            let order = ODataOrderBy(vec![OrderKey {
                field: "reference".to_owned(),
                dir: order_dir,
            }]);
            let cursor = CursorV1 {
                k: vec![last_reference],
                o: order_dir,
                s: order.to_signed_tokens(),
                f: query.filter_hash.clone(),
                d: "fwd".to_owned(),
            };
            Some(
                cursor
                    .encode()
                    .map_err(|e| DomainError::internal(format!("cursor encode failed: {e}")))?,
            )
        } else {
            None
        };

        Ok((
            items,
            PageInfo {
                next_cursor,
                // Backward pagination is out of scope for this endpoint
                // (ADR-0005 describes only a forward walk); always `None`.
                prev_cursor: None,
                limit,
            },
        ))
    }

    /// The PDP-permitted type clamp (ADR-0005, ADR-0010) — computed **before**
    /// step 1 so it becomes step 1's own SQL type predicate, rather than an
    /// in-memory filter applied after unpermitted rows have already reached
    /// the process. ONE PDP evaluation of `required_action` on the base
    /// credential type (it must permit and include the caller's tenant) — a
    /// plain read names `list`; selecting `secret` names `read_secret` alone
    /// (ADR-0004) — answering with a constraint on the credential type
    /// and/or reference, reduced to the row predicates admitted for the
    /// caller's tenant, then narrowed by the caller's own `$filter type in
    /// (…)`. `AccessDenied` and a scope that excludes the caller's tenant
    /// (counted via `cross_tenant_denied`) both are
    /// `AccessDenied` (403, before any lookup — reads authorize first, like
    /// writes), never an empty clamp, and so is a decision that admits nothing
    /// (every set empty, or only unregistered types); any other PDP error
    /// propagates. The page is empty only when the caller's `$filter type`
    /// shares no type with the grant, or no row matches.
    async fn permitted_rows(
        &self,
        ctx: &SecurityContext,
        req: TenantId,
        caller_type_in: Option<&[Uuid]>,
        required_action: &str,
    ) -> Result<RowClamp, DomainError> {
        let scope = match self.authorize_actions(ctx, req, &[required_action]).await {
            Ok(scope) => scope,
            Err(e) => return Err(e),
        };
        Ok(authz::row_clamp(&scope, req.0).restrict_to(caller_type_in))
    }

    /// Read the value of one [`SecretReadJob`]: `Ok(None)` when the item has no
    /// value and is omitted; an error carries the reference and the GTS type
    /// for the audit record.
    async fn read_job(
        &self,
        plugin: &Arc<dyn CredStorePluginClientV2>,
        ctx: &SecurityContext,
        req: TenantId,
        subject: OwnerId,
        chain: &[Uuid],
        job: SecretReadJob,
    ) -> Result<Option<SecretListItem>, (SecretRef, String, DomainError)> {
        let read = self
            .read_value_for_row(plugin, ctx, req, subject, &job.key, chain, &job.winner)
            .await;
        match read {
            Ok(ValueRead::Served(value, row)) => Ok(Some(job.into_item(&row, Some(value)))),
            // Expired by a concurrent write: the same item as for a row
            // found expired up front, not audited either.
            Ok(ValueRead::Expired(row)) => Ok(Some(job.into_item(&row, None))),
            // The relevant metric is already recorded.
            Ok(ValueRead::Missing) => Ok(None),
            // The record was deleted or replaced by another one between
            // the row query and the value read. Like every other missing
            // value, the item is skipped rather than failing the page;
            // nothing was resolved, so nothing is audited.
            Err(DomainError::NotFound) => {
                self.metrics.read_outcome(ReadOutcome::Miss);
                Ok(None)
            }
            Err(err) => Err((job.key, job.gts_id, err)),
        }
    }

    /// Shared tail (ADR-0005 steps 6-9): fetch `references`'
    /// rows whole (unclamped by type — see the comment at the call site
    /// below), reduce each to one item, drop what `allowed` (computed
    /// by [`Self::permitted_rows`] before step 1) does not cover, apply the
    /// in-memory filters, and (the secret read) read each winner's value.
    #[allow(
        clippy::too_many_arguments,
        reason = "every input the shared reduction+authorization tail needs; splitting it into \
                  a struct would only move the same eight names one level down"
    )]
    async fn reduce_and_authorize(
        &self,
        ctx: &SecurityContext,
        req: TenantId,
        subject: OwnerId,
        chain: &[Uuid],
        references: &[String],
        parsed_filter: &ParsedFilter,
        allowed: &RowClamp,
        with_secrets: bool,
    ) -> Result<ListedItems, DomainError> {
        if references.is_empty() {
            return Ok(if with_secrets {
                ListedItems::Secrets(Vec::new())
            } else {
                ListedItems::Credentials(Vec::new())
            });
        }

        // Step 2: every visible row of `references`, whole and unclamped by
        // type. Type consistency is checked on write in both directions but
        // only at creation (and `private` records are exempt), so rows of one
        // reference can differ in type (a race between creates, a private
        // record). Reduction here must see every row a point read would see —
        // a type clamp at this step could make the list show, or serve the
        // value of, a reference the point read never resolves to; the value
        // is served only from a decisive row of the effective record's type.
        let rows = self
            .repo
            .list_candidates_for_references(req, subject, chain, references)
            .await?;
        let mut by_reference: HashMap<String, Vec<SecretRow>> = HashMap::new();
        for row in rows {
            by_reference
                .entry(row.reference.clone())
                .or_default()
                .push(row);
        }

        let plugin: Option<Arc<dyn CredStorePluginClientV2>> = if with_secrets {
            Some(self.plugins.resolve().await?)
        } else {
            None
        };

        // Phase (a): the synchronous pass. Builds, per reference in order,
        // the `Credential` of a metadata item, or (reading secrets, never
        // building a `Credential`) the `SecretReadJob` phase (b) reads from;
        // skips exactly the cases it skips today (structurally-unreachable
        // step-1/step-2 mismatch, the override-type-consistency invariant, a
        // post-reduction filter miss, a `declared`/value-less winner).
        let mut credentials: Vec<Credential> = Vec::new();
        let mut jobs: Vec<SecretReadJob> = Vec::new();
        let mut slots: Vec<Slot> = Vec::new();
        let now = time::OffsetDateTime::now_utc();
        let mut resolved_types: HashMap<Uuid, ResolvedSecretType> = HashMap::new();
        for reference in references {
            let Some(group) = by_reference.get(reference) else {
                // Step 1 selected this reference because a row matching its
                // predicate existed; step 2 uses the same predicate over
                // the same reference, so this is structurally unreachable.
                continue;
            };
            let Some(reduced) = reduce::reduce_reference(group, req, subject, chain) else {
                continue;
            };

            let effective_type = reduced.effective.secret_type_uuid;
            if !allowed.admits(effective_type, &reduced.effective.reference) {
                // An authorization guard: the winner's type is not admitted,
                // so the reference is dropped rather than surfaced.
                continue;
            }
            let resolved = match resolved_types.entry(effective_type) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(self.resolve_stored(effective_type).await?),
            };

            if !parsed_filter.matches_post_reduction(
                reduced.effective.sharing,
                reduced.own.map(|o| o.fallback),
                reduced.effective.expires_at,
            ) {
                continue;
            }

            let key = SecretRef::new(reference.clone()).map_err(|e| {
                DomainError::internal(format!("stored reference failed SecretRef validation: {e}"))
            })?;

            if !with_secrets {
                credentials.push(build_credential(&key, resolved.gts_id.clone(), &reduced));
                continue;
            }

            // A value only from a decisive row of the effective record's
            // type, checked before expiry: another-type winner omits the
            // item and never yields an expired-metadata item.
            let Some(winner) = reduced.value_row else {
                continue;
            };
            if winner.is_expired(now) {
                // Expiry applies to the secret, not to the record: the item
                // is returned with its reference, type and expiry and no
                // secret. The request does not fail because of it, and no
                // value read is attempted or audited.
                slots.push(Slot::Ready(SecretListItem {
                    reference: key,
                    secret_type: resolved.gts_id.clone(),
                    expires_at: reduced.effective.expires_at,
                    secret: None,
                }));
                continue;
            }
            if winner.value_version.is_none() {
                continue;
            }
            slots.push(Slot::Read(jobs.len()));
            jobs.push(SecretReadJob {
                key,
                effective_id: reduced.effective.id,
                expires_at: reduced.effective.expires_at,
                winner: winner.clone(),
                gts_id: resolved.gts_id.clone(),
            });
        }

        if !with_secrets {
            return Ok(ListedItems::Credentials(credentials));
        }
        if jobs.is_empty() {
            return Ok(ListedItems::Secrets(
                slots
                    .into_iter()
                    .filter_map(|slot| match slot {
                        Slot::Ready(item) => Some(item),
                        Slot::Read(_) => None,
                    })
                    .collect(),
            ));
        }

        // Phase (b): the winners' value reads, fanned out with bounded
        // parallelism (DESIGN §4.6) instead of one at a time. `self`,
        // `plugin`, `ctx`, and `chain` are all shared references, so
        // `buffer_unordered` inside this async fn — never `tokio::spawn` —
        // is enough; the futures never need to outlive this call.
        //
        // Set whenever `with_secrets` is true, which the `!with_secrets`
        // early return above already ruled out.
        let Some(plugin) = plugin.as_ref() else {
            return Err(DomainError::internal(
                "a secret read reached the read step without a resolved plugin",
            ));
        };

        // Each job is moved into its future by value: borrowing it from `jobs`
        // trips rustc's "implementation of `FnOnce` is not general enough" once
        // `Service::list_secrets` is driven through a generic handler.
        let job_count = jobs.len();
        let mut reads = stream::iter(jobs.into_iter().enumerate().map(|(index, job)| async move {
            let outcome = self.read_job(plugin, ctx, req, subject, chain, job).await;
            (index, outcome)
        }))
        .buffer_unordered(SECRET_READ_CONCURRENCY);

        // Item order in the response must match reference order regardless
        // of completion order, so results land by index rather than being
        // pushed as they arrive.
        let mut read_results: Vec<Option<SecretListItem>> = (0..job_count).map(|_| None).collect();
        let mut first_err: Option<DomainError> = None;
        while let Some((index, outcome)) = reads.next().await {
            match outcome {
                Ok(item) => read_results[index] = item,
                Err((key, gts_id, err)) => {
                    // The failed read was authorized and attempted; no
                    // secret is returned for it or for anything else.
                    self.audit_event(
                        ctx,
                        &key,
                        &gts_id,
                        AuditOperation::Read,
                        AuditOutcome::Failure,
                    )
                    .await;
                    // One backend failure fails the whole request: stop
                    // starting new reads (dropping `reads` below never polls
                    // its still-buffered futures again) without waiting for
                    // whatever is already in flight.
                    first_err = Some(err);
                    break;
                }
            }
        }
        drop(reads);
        if let Some(err) = first_err {
            return Err(err);
        }

        let mut items = Vec::with_capacity(slots.len());
        for slot in slots {
            let index = match slot {
                Slot::Ready(item) => {
                    items.push(item);
                    continue;
                }
                Slot::Read(index) => index,
            };
            // A missing value is omitted, not reported (ADR-0004).
            let Some(item) = read_results[index].take() else {
                continue;
            };
            items.push(item);
        }

        // One audit record per secret returned, published together so the
        // bounded wait is paid once, not once per item.
        let returned = items.iter().filter(|item| item.secret.is_some());
        futures::future::join_all(returned.map(|item| {
            self.audit_event(
                ctx,
                &item.reference,
                &item.secret_type,
                AuditOperation::Read,
                AuditOutcome::Success,
            )
        }))
        .await;

        Ok(ListedItems::Secrets(items))
    }
}

#[cfg(test)]
#[path = "list_tests.rs"]
mod tests;

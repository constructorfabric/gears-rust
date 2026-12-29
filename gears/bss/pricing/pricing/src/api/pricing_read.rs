//! Authorized in-process pricing reads over the same snapshots as REST.
use crate::{
    api::rest::authoring::{
        AuthoringState,
        support::{self, DoorError},
    },
    authz::{self, OwnerTenant, ResourceRef, actions, resource_types},
    domain::{
        money::{self, PriceData},
        plan::sells_on,
        price_book_entry::Model,
        resolve::Source,
    },
    infra::{
        plan_revisions,
        pricing_reads::{
            self, PriceSnapshot, ReadSnapshot, plan_conflict, plan_missing, read_failure,
        },
        storage::repo::{plan_repo, plan_revision_repo},
    },
};
use authz_resolver_sdk::{PolicyEnforcer, pep::ResourceType};
use bss_pricing_sdk::{
    digest::{money_digest, template_digest},
    read::{
        AcceptedBinding, BindingSelection, ChargeKind, ImmutablePrice, IncompleteCommercialInputs,
        PLAN_LABELS_MAX, PlanLabel, PlanLabels, PlanLabelsQuery, PlanQuery, PriceModel, PriceQuery,
        PriceState, PricingReadV1, PublishedPlan, PublishedPlanPage, PublishedPlansQuery,
        ResolveQuery, ResolvedBindings, ResolvedCell, RevisionRef, Tier,
    },
    terms::{BillingCycle, BillingTiming, InputSource, InvoiceInputs, Rounding},
};
use std::sync::Arc;
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::secure::AccessScope;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// Only a successful service plan gate can grant access to the prices selected
/// by that plan. Keep construction private so a caller cannot opt out of price checks.
#[derive(Clone)]
pub(crate) struct BoundPriceScope(AccessScope);

impl BoundPriceScope {
    pub(crate) fn scope(&self) -> &AccessScope {
        &self.0
    }
}

/// Real pricing read provider; authorization is evaluated for every invocation.
pub struct PricingReadProvider {
    state: Arc<AuthoringState>,
    enforcer: Arc<PolicyEnforcer>,
}
impl PricingReadProvider {
    /// Attach the shared runtime and policy enforcer.
    #[must_use]
    pub fn new(state: Arc<AuthoringState>, enforcer: Arc<PolicyEnforcer>) -> Self {
        Self { state, enforcer }
    }
    /// Keep the full plan scope for revision reads. Its resource id does not
    /// apply to the prices that the authorized revision selects (D-571).
    pub(crate) async fn commercial_plan_scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<(AccessScope, Option<BoundPriceScope>), CanonicalError> {
        authenticate(ctx)?;
        let plan = &resource_types::PLAN;
        if authz::takes_service_read(ctx, tenant) {
            let scope = self.service_scope(ctx, tenant, plan, Some(id)).await?;
            let related = BoundPriceScope(scope.tenant_only());
            Ok((scope, Some(related)))
        } else {
            Ok((self.read_gate(ctx, tenant, plan, Some(id)).await?, None))
        }
    }

    /// Fulfilment without a service receipt grant needs a direct price read.
    pub(crate) async fn price_scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<AccessScope, CanonicalError> {
        authenticate(ctx)?;
        self.read_gate(ctx, tenant, &resource_types::PRICE, Some(id))
            .await
    }
    /// `resource × read` in the caller's own tenant, with the resource's id when the read names
    /// one. The explicit catalog tenant is a resource hint, never authority: the shared gate
    /// verifies it is contained in the compiled PDP constraints before any storage access. The
    /// caller is already authenticated.
    async fn read_gate(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        resource: &ResourceType,
        id: Option<Uuid>,
    ) -> Result<AccessScope, CanonicalError> {
        authz::access_scope(
            &self.enforcer,
            ctx,
            resource,
            actions::READ,
            Some(OwnerTenant(tenant)),
            id.map(ResourceRef),
        )
        .await
        .map_err(|e| read_denied(resource, e))
    }
    /// The gate of the read contract's single-resource reads (D-567): `price` (`price`), and
    /// `resolve` and `current_revision` (`plan`).
    ///
    /// A caller of the catalog's tenant, and any caller that is not a platform service subject,
    /// asks `read` (D-523), unchanged. A platform service subject of another tenant
    /// ([`authz::takes_service_read`]) takes the service read path instead, with the resource's
    /// id ([`Self::service_scope`]).
    async fn contract_read_scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        resource: &ResourceType,
        id: Uuid,
    ) -> Result<AccessScope, CanonicalError> {
        authenticate(ctx)?;
        if authz::takes_service_read(ctx, tenant) {
            self.service_scope(ctx, tenant, resource, Some(id)).await
        } else {
            self.read_gate(ctx, tenant, resource, Some(id)).await
        }
    }
    /// Authorize every revision before deriving access to its bound prices.
    /// All revisions share the explicit seller filter and each grant must
    /// contain that seller. An empty basket grants no related access.
    pub(crate) async fn commercial_plan_scopes(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        ids: &[Uuid],
        batch_size: std::num::NonZeroUsize,
    ) -> Result<(Vec<AccessScope>, Option<BoundPriceScope>), CanonicalError> {
        authenticate(ctx)?;
        let service = authz::takes_service_read(ctx, tenant);
        let action = if service {
            actions::SERVICE_READ
        } else {
            actions::READ
        };
        let scopes = authz::access_scopes(
            &self.enforcer,
            ctx,
            &resource_types::PLAN,
            action,
            OwnerTenant(tenant),
            ids,
            batch_size,
        )
        .await
        .map_err(pricing_reads::plan_denied)?;
        let related = scopes
            .first()
            .filter(|_| service)
            .map(|scope| BoundPriceScope(scope.tenant_only()));
        Ok((scopes, related))
    }

    /// Ordinary commercial reads require a separate decision for each price.
    pub(crate) async fn price_scopes(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        ids: &[Uuid],
        batch_size: std::num::NonZeroUsize,
    ) -> Result<Vec<AccessScope>, CanonicalError> {
        authenticate(ctx)?;
        authz::access_scopes(
            &self.enforcer,
            ctx,
            &resource_types::PRICE,
            actions::READ,
            OwnerTenant(tenant),
            ids,
            batch_size,
        )
        .await
        .map_err(pricing_reads::price_denied)
    }
    /// Collection gate for plan lists and hold policy (D-569, D-571): `plan:read` in the catalog's tenant with no resource
    /// id, the explicit tenant a hint the PDP constraints must contain. The scope it compiles
    /// narrows the storage read, so a plan the caller may not read is left out of the answer
    /// rather than refused. A platform service subject of another tenant takes the service read
    /// path instead, with no resource id: its scope narrows the read the same way (D-567). The
    /// caller is authenticated first, by [`authenticate`].
    pub(crate) async fn list_scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
    ) -> Result<AccessScope, CanonicalError> {
        if authz::takes_service_read(ctx, tenant) {
            self.service_scope(ctx, tenant, &resource_types::PLAN, None)
                .await
        } else {
            self.read_gate(ctx, tenant, &resource_types::PLAN, None)
                .await
        }
    }
    /// The service read path (D-567): one decision on `resource × service_read`, with `tenant` as
    /// the decision's context tenant under `RootOnly` and as the single target, with the
    /// resource's id when the read names one ([`authz::service_access_scope`]). The scope must
    /// hold `tenant`, else the read is refused. The read then filters by that scope and `tenant`,
    /// as every read does. Nothing is trusted in-process: the subject type only chose this
    /// question, and a role that names only `read` does not reach it. The caller is already
    /// authenticated.
    async fn service_scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        resource: &ResourceType,
        id: Option<Uuid>,
    ) -> Result<AccessScope, CanonicalError> {
        authz::service_access_scope(
            &self.enforcer,
            ctx,
            resource,
            actions::SERVICE_READ,
            OwnerTenant(tenant),
            id.map(ResourceRef),
        )
        .await
        .map_err(|e| read_denied(resource, e))
    }
}
/// A refused gate of a single-resource read, as the resource it asked about: `price` for a price,
/// `plan` for a revision or a plan. An unreachable PDP stays 503.
fn read_denied(resource: &ResourceType, error: authz::AuthzError) -> CanonicalError {
    if resource.name() == resource_types::PRICE.name() {
        pricing_reads::price_denied(error)
    } else {
        pricing_reads::plan_denied(error)
    }
}
/// Every read refuses a caller with no authenticated subject before it asks the PDP.
fn authenticate(ctx: &SecurityContext) -> Result<(), CanonicalError> {
    if support::authenticated(ctx) {
        Ok(())
    } else {
        Err(CanonicalError::unauthenticated()
            .with_reason("AUTHENTICATION_REQUIRED")
            .create())
    }
}
#[async_trait::async_trait]
impl PricingReadV1 for PricingReadProvider {
    async fn price(
        &self,
        ctx: &SecurityContext,
        query: PriceQuery,
    ) -> Result<ImmutablePrice, CanonicalError> {
        let scope = self
            .contract_read_scope(
                ctx,
                query.catalog.tenant_id,
                &resource_types::PRICE,
                query.price_id,
            )
            .await?;
        let snapshot = support::transaction_door_read(&self.state.db.db(), move |tx| {
            let scope = scope.clone();
            Box::pin(async move {
                pricing_reads::load_price(tx, &scope, query.catalog.tenant_id, query.price_id).await
            })
        })
        .await
        .map_err(|e| read_failure(e, pricing_reads::price_conflict))?;
        project_price(&snapshot)
    }
    async fn resolve(
        &self,
        ctx: &SecurityContext,
        query: ResolveQuery,
    ) -> Result<ResolvedBindings, CanonicalError> {
        // On the service read path the SKU versions and the tenant settings are still read as
        // pricing's system actor for the catalog's tenant (D-424, D-557): no grant of the caller's
        // is needed in Products or in the Settings Service.
        let scope = self
            .contract_read_scope(
                ctx,
                query.catalog.tenant_id,
                &resource_types::PLAN,
                query.revision_id,
            )
            .await?;
        project_resolution(&pricing_reads::load_resolution(&self.state, scope, ctx, query).await?)
    }
    async fn current_revision(
        &self,
        ctx: &SecurityContext,
        query: PlanQuery,
    ) -> Result<RevisionRef, CanonicalError> {
        let tenant = query.catalog.tenant_id;
        let scope = self
            .contract_read_scope(ctx, tenant, &resource_types::PLAN, query.plan_id)
            .await?;
        let now = crate::infra::storage::stored_now();
        let correlation = Uuid::now_v7();
        support::transaction_with_events(
            &self.state.db.db(),
            &self.state.outbox,
            move |tx, outbox| {
                let scope = scope.clone();
                Box::pin(async move {
                    plan_repo::find(tx, &scope, tenant, query.plan_id)
                        .await?
                        .ok_or_else(|| plan_missing("plan"))?;
                    plan_revisions::catch_up(tx, &outbox, tenant, query.plan_id, now, correlation)
                        .await?;
                    let plan = plan_repo::find(tx, &scope, tenant, query.plan_id)
                        .await?
                        .ok_or_else(|| plan_missing("plan"))?;
                    // Related revisions are read only after the plan passed the PDP-derived scope.
                    let children = AccessScope::for_tenant(tenant);
                    let revision = plan_revision_repo::for_plan(tx, &children, tenant, plan.id)
                        .await?
                        .into_iter()
                        .find(|r| Some(r.rev_no) == plan.published_rev && r.state == "published")
                        .ok_or_else(|| plan_conflict("PLAN_UNPUBLISHED"))?;
                    Ok::<_, DoorError>(RevisionRef {
                        plan_id: plan.id,
                        revision_id: revision.id,
                        revision_no: revision.rev_no,
                    })
                })
            },
        )
        .await
    }
    async fn published_plans(
        &self,
        ctx: &SecurityContext,
        query: PublishedPlansQuery,
    ) -> Result<PublishedPlanPage, CanonicalError> {
        authenticate(ctx)?;
        let tenant = query.catalog.tenant_id;
        let scope = self.list_scope(ctx, tenant).await?;
        let today = self.state.today();
        let filter = plan_repo::PlanListFilter {
            text: None,
            sku: None,
            selling: Some(true),
            change: Vec::new(),
            today,
        };
        let mut odata = toolkit_odata::ODataQuery::new();
        if let Some(limit) = query.limit {
            odata = odata.with_limit(limit);
        }
        if let Some(token) = query.cursor.as_deref() {
            // A token the list did not issue is refused as the REST list refuses it.
            odata = odata
                .with_cursor(toolkit_odata::CursorV1::decode(token).map_err(CanonicalError::from)?);
        }
        let backend = self.state.db.db().backend();
        // The REST list's own read (D-485), narrowed to the plans that sell today (D-484), so the
        // two answers cannot drift apart.
        // Exhausted contention is a plan conflict, as every other refusal of this read is a plan's.
        let list = support::transaction_door_read(&self.state.db.db(), move |tx| {
            let (scope, filter, odata) = (scope.clone(), filter.clone(), odata.clone());
            Box::pin(async move {
                crate::api::rest::authoring::plans::list(
                    tx, &scope, tenant, backend, &filter, &odata,
                )
                .await
            })
        })
        .await
        .map_err(|e| read_failure(e, plan_conflict))?;
        Ok(PublishedPlanPage {
            items: list
                .items
                .into_iter()
                .filter_map(|plan| {
                    // A selling plan always has a revision in effect (D-447); one without is
                    // skipped rather than offered with nothing to name.
                    let in_effect = plan.in_effect?;
                    // The book and the trial of the revision in effect, from its header (D-542,
                    // D-570): the plan's `current` revision may be a draft with others. Every
                    // revision has a header, so the one in effect is always found.
                    let header = plan
                        .revisions
                        .iter()
                        .find(|header| header.id == in_effect.revision_id)?;
                    let (currency, trial) = (header.book.currency.clone(), header.trial);
                    Some(PublishedPlan {
                        plan_id: plan.id,
                        code: plan.code,
                        name: plan.name,
                        revision: RevisionRef {
                            plan_id: plan.id,
                            revision_id: in_effect.revision_id,
                            revision_no: in_effect.rev_no,
                        },
                        currency,
                        trial: trial.map(Into::into),
                    })
                })
                .collect(),
            next_cursor: list.page_info.next_cursor,
        })
    }
    async fn plan_labels(
        &self,
        ctx: &SecurityContext,
        query: PlanLabelsQuery,
    ) -> Result<PlanLabels, CanonicalError> {
        authenticate(ctx)?;
        // The bound counts distinct plans: a repeated id names one plan and reads one row.
        let mut ids = query.plan_ids;
        ids.sort_unstable();
        ids.dedup();
        // The bound keeps the read to one statement of a known size; it is checked before the
        // PDP is asked, so an oversized call costs no authorization round trip.
        if ids.len() > PLAN_LABELS_MAX {
            return Err(pricing_reads::plan_invalid("plan_ids", "PLAN_IDS_TOO_MANY"));
        }
        let tenant = query.catalog.tenant_id;
        let scope = self.list_scope(ctx, tenant).await?;
        // No ids name no plans: nothing to read once the caller's plan read is decided.
        if ids.is_empty() {
            return Ok(PlanLabels { items: Vec::new() });
        }
        let today = self.state.today();
        // One `find_many` statement whatever the number of ids; an id the tenant does not hold,
        // or one outside the scope, has no row. Reading only, a due scheduled revision is
        // reported as selling before its switch is persisted, as the REST list and
        // `published_plans` report it. Exhausted contention is a plan conflict.
        let plans = support::transaction_door_read(&self.state.db.db(), move |tx| {
            let (scope, ids) = (scope.clone(), ids.clone());
            Box::pin(async move { Ok(plan_repo::find_many(tx, &scope, tenant, &ids).await?) })
        })
        .await
        .map_err(|e| read_failure(e, plan_conflict))?;
        Ok(PlanLabels {
            items: plans
                .into_iter()
                .map(|plan| PlanLabel {
                    selling: sells_on(
                        plan.published_revision_id.is_some(),
                        plan.scheduled_from,
                        today,
                    ),
                    plan_id: plan.id,
                    code: plan.code,
                    name: plan.name,
                })
                .collect(),
        })
    }
}
fn corrupt(detail: impl Into<String>) -> CanonicalError {
    let detail = detail.into();
    tracing::error!(%detail, "corrupt stored pricing row");
    CanonicalError::internal(detail).create()
}
/// The contract's model of money already read as stored: each value within its field's limit.
fn price_model(
    price_id: Uuid,
    model: Model,
    data: PriceData,
) -> Result<PriceModel, CanonicalError> {
    if let Some(e) = money::validate(model, &data).first() {
        return Err(corrupt(format!("price {price_id}: {}", e.code)));
    }
    Ok(match data {
        PriceData::Flat { amount } => PriceModel::Flat { amount },
        PriceData::PerUnit { rate } => PriceModel::PerUnit { unit_amount: rate },
        PriceData::Package {
            package_size,
            package_price,
        } => PriceModel::Package {
            package_size,
            package_price,
        },
        PriceData::Tiers { tiers } => {
            let tiers = tiers
                .into_iter()
                .map(|t| Tier {
                    up_to: t.up_to,
                    rate: t.rate,
                })
                .collect();
            if model == Model::Volume {
                PriceModel::Volume { tiers }
            } else {
                PriceModel::Graduated { tiers }
            }
        }
    })
}
/// The price as the contract serves it, read as every other read reads a stored price
/// (`price_repo::in_book`): money and fee in canonical text, and the currency spec stored on the
/// row, whose code must be its book's (`book_currency`). Its scale is never the current table's.
fn immutable(
    row: &crate::infra::storage::entity::price::Model,
    model: Model,
    book_currency: &str,
) -> Result<ImmutablePrice, CanonicalError> {
    let price = crate::infra::storage::repo::price_repo::in_book(row, model, book_currency)
        .map_err(|e| corrupt(e.to_string()))?;
    let data = price
        .price
        .ok_or_else(|| corrupt(format!("price {}: no money", row.id)))?;
    let mut p = ImmutablePrice {
        price_id: row.id,
        price_book_entry_id: row.price_book_entry_id,
        money_digest: [0; 32],
        currency: price.currency,
        model: price_model(row.id, model, data)?,
        minimum_fee: price.min_fee,
        effective_from: row.effective_from,
        ends_on: row
            .temporary_until
            .or_else(|| row.closed_explicitly.then_some(row.effective_to).flatten()),
        state: price_state(row)?,
    };
    p.money_digest = money_digest(&p);
    Ok(p)
}
/// The stored state of a price the read serves: approved, or cancelled (D-520). The reads load no
/// other state, so another one here is a corrupt row.
fn price_state(
    row: &crate::infra::storage::entity::price::Model,
) -> Result<PriceState, CanonicalError> {
    use crate::domain::price::PriceState as Stored;
    match row.state.parse::<Stored>() {
        Ok(Stored::Approved) => Ok(PriceState::Approved),
        Ok(Stored::Cancelled) => Ok(PriceState::Cancelled),
        // Written out, so a state added to the domain is a compile error here.
        Ok(Stored::Draft | Stored::Pending | Stored::Rejected) | Err(_) => Err(corrupt(format!(
            "price {}: state {} is not served",
            row.id, row.state
        ))),
    }
}
fn project_price(s: &PriceSnapshot) -> Result<ImmutablePrice, CanonicalError> {
    let model = s.entry.model.parse().map_err(|_| {
        corrupt(format!(
            "entry {} price {}: invalid stored price model {}",
            s.entry.id, s.row.id, s.entry.model
        ))
    })?;
    immutable(&s.row, model, &s.book.currency)
}
fn incomplete(field: &'static str) -> CanonicalError {
    IncompleteCommercialInputs { field }.into()
}
fn required(value: Option<&str>, field: &'static str) -> Result<String, CanonicalError> {
    value
        .filter(|v| !v.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| incomplete(field))
}
pub(crate) fn project_resolution(s: &ReadSnapshot) -> Result<ResolvedBindings, CanonicalError> {
    let mut cells = Vec::new();
    for r in &s.resolved {
        for chain in &r.chains {
            let selection = BindingSelection {
                item_id: r.item_id,
                dimension_value: chain.dim_value.clone(),
            };
            let binding = chain
                .binding
                .as_ref()
                .map(|b| {
                    let version = s
                        .versions
                        .get(&r.sku_id)
                        .ok_or_else(|| incomplete("sku_version"))?;
                    if version.published_version <= 0 {
                        return Err(incomplete("sku_version"));
                    }
                    let entry = s
                        .context
                        .items
                        .iter()
                        .find(|i| i.id == r.item_id)
                        .and_then(|i| i.entry.as_ref())
                        .ok_or_else(|| incomplete("entry"))?;
                    let inputs = s.inputs.get(&r.item_id).ok_or_else(|| {
                        corrupt(format!("item {}: resolved inputs missing", r.item_id))
                    })?;
                    let template = required(
                        inputs.invoice_line_template.value.as_deref(),
                        "invoice_template",
                    )?;
                    let template_source = match inputs
                        .invoice_line_template
                        .source
                        .ok_or_else(|| incomplete("template_source"))?
                    {
                        Source::Entry => InputSource::Entry,
                        Source::Sku => InputSource::SkuVersion,
                        Source::Tenant => InputSource::SellerSettings,
                    };
                    let timing = match inputs.billing_timing.value.as_deref() {
                        Some("advance") => BillingTiming::Advance,
                        Some("arrears") => BillingTiming::Arrears,
                        _ => return Err(incomplete("billing_timing")),
                    };
                    let kind = match entry.charge_kind {
                        crate::domain::price_book_entry::ChargeKind::Recurring => {
                            ChargeKind::Recurring
                        }
                        crate::domain::price_book_entry::ChargeKind::Usage => ChargeKind::Usage,
                        crate::domain::price_book_entry::ChargeKind::OneTime => ChargeKind::OneTime,
                    };
                    if kind == ChargeKind::Usage {
                        required(version.content.unit.as_deref(), "unit")?;
                    }
                    let recurring_period = match entry.period.as_deref() {
                        None => None,
                        Some("month") => Some(BillingCycle::Month),
                        Some("year") => Some(BillingCycle::Year),
                        _ => return Err(incomplete("recurring_period")),
                    };
                    let row = s.rows.get(&b.price.id).ok_or_else(|| {
                        corrupt(format!("price {}: bound price missing", b.price.id))
                    })?;
                    // The invoice line posts at this price's stored scale, `price.currency`.
                    let price = immutable(row, entry.model, &s.currency)?;
                    if price.price_book_entry_id != entry.id {
                        return Err(corrupt(format!(
                            "price {} entry {}: bound price entry mismatch",
                            b.price.id, entry.id
                        )));
                    }
                    Ok(AcceptedBinding {
                        item_id: r.item_id,
                        price_book_entry_id: entry.id,
                        dimension_key: s.dimensions.get(&entry.id).cloned().flatten(),
                        dimension_value: chain.dim_value.clone(),
                        sku_id: r.sku_id,
                        sku_version: version.published_version,
                        sku_code: required(Some(&version.content.code), "sku_code")?,
                        sku_name: required(Some(&version.content.name), "sku_name")?,
                        unit: version.content.unit.clone(),
                        meter: match kind {
                            ChargeKind::Usage => version
                                .content
                                .usage_type_ref
                                .as_deref()
                                .map(crate::domain::usage_policy::meter_ref),
                            _ => None,
                        },
                        price,
                        kind,
                        recurring_period,
                        via_default: chain.dim_value.is_some() && b.dim_used().is_none(),
                        usage_rating_policy: s
                            .policies
                            .get(&entry.id)
                            .map(crate::infra::usage_policy_wire::UsageRatingPolicy::typed)
                            .transpose()
                            .map_err(DoorError::from)?,
                        invoice: InvoiceInputs {
                            template_digest: template_digest(&template),
                            template,
                            template_source,
                            gl_code: required(inputs.gl_code.value.as_deref(), "gl_code")?,
                            tax_category: required(
                                inputs.tax_category.value.as_deref(),
                                "tax_category",
                            )?,
                            timing,
                            rounding: Rounding::HalfEven,
                        },
                    })
                })
                .transpose()?;
            cells.push(ResolvedCell { selection, binding });
        }
    }
    Ok(ResolvedBindings {
        plan_id: s.revision.plan_id,
        revision_id: s.revision.id,
        cells,
        trial: plan_revisions::stored_trial(&s.revision).map_err(DoorError::from)?,
    })
}
